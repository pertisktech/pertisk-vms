use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use pertisk_net::{NetError, NetworkPool};
use pertisk_storage::{Rbd, StorageError, VolumePool, Zfs, allocated_bytes};
use pertisk_types::{
    AddRepositoryRequest, AptActionResult, AptRepository, AttachDiskRequest, AttachIsoRequest,
    AttachNicRequest, CloneVmRequest, CloneVmSnapshotRequest, CloneVolumeRequest, CloudInitConfig,
    CloudInitIsoRequest, CloudInitNetwork, ClusterMetrics, ConsoleInfo, ConsoleType,
    CreateNetworkRequest, CreateTemplateRequest, CreateVmBackupRequest, CreateVmSnapshotRequest,
    CreateVolumeRequest, DiskSpec, DrainResponse, DriverKind, HostConfig, HostInfo,
    HostPowerResult, ImportIsoRequest, IsoRecord, NetSpec, NetworkId, NetworkMode, NetworkRecord,
    NodeId, NodeMetrics, NotifyConfig, RebalanceResponse, RenameNetworkRequest,
    RenameVolumeRequest, ResizeVolumeRequest, SerialChunk, SetBackupScheduleRequest,
    SetRepositoryRequest, SetSnapshotScheduleRequest, SmtpTls, SnapshotRequest, StorageBackend,
    UpdateIsoRequest, UpdateNetworkRequest, UpdateSnapshotRequest, UpdateVmBackupRequest,
    UpdateVmRequest, UpdateVolumeRequest, UpdatesStatus, VmBackupDisk, VmBackupRecord,
    VmBackupSchedule, VmId, VmMetrics, VmRecord, VmSnapshotSchedule, VmSpec, VmState, VolumeFormat,
    VolumeId, VolumeRecord, default_cloud_user, is_guest_ipv4, probe_host, probe_host_addrs,
};
use pertisk_vmm::VmmBackend;
use thiserror::Error;

use crate::Store;
use crate::cluster::{self, Cluster, NodeLoad};
use crate::console::ConsoleHub;
use crate::control::{AuthUser, ControlError, ControlStore};
use crate::metrics::{self, MetricsCache};

#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("vm not found: {0}")]
    NotFound(VmId),
    #[error("name already exists: {0}")]
    NameTaken(String),
    #[error("vm id already exists: {0}")]
    IdTaken(VmId),
    #[error("vm {0} must be stopped to {1}")]
    MustBeStopped(VmId, &'static str),
    #[error("vm {0} is a template; cannot {1}")]
    IsTemplate(VmId, &'static str),
    #[error("volume {0} is attached to a vm")]
    VolumeBusy(VolumeId),
    #[error("iso {0} is attached to a vm")]
    IsoBusy(String),
    #[error("network {0} is attached to a vm")]
    NetworkBusy(NetworkId),
    #[error("backup not found: {0}")]
    BackupNotFound(String),
    #[error("no cluster quorum")]
    NoQuorum,
    #[error("node is fenced (lost quorum)")]
    Fenced,
    #[error("insufficient host capacity: {0}")]
    Capacity(String),
    #[error("no node has capacity for this vm ({0})")]
    Unschedulable(String),
    #[error("cluster peer: {0}")]
    Peer(String),
    #[error("apt: {0}")]
    Apt(String),
    #[error("host power: {0}")]
    HostPower(String),
    #[error(transparent)]
    Control(#[from] ControlError),
    #[error(transparent)]
    Types(#[from] pertisk_types::TypesError),
    #[error(transparent)]
    Vmm(#[from] pertisk_vmm::VmmError),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Net(#[from] NetError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    TomlDe(#[from] toml::de::Error),
    #[error(transparent)]
    TomlSer(#[from] toml::ser::Error),
}

#[derive(Clone)]
pub struct Service {
    vmm: Arc<VmmBackend>,
    store: Arc<Store>,
    volumes: Arc<VolumePool>,
    networks: Arc<NetworkPool>,
    control: Arc<ControlStore>,
    cluster: Arc<Cluster>,
    console: ConsoleHub,
    http: reqwest::Client,
    rebuild: Arc<tokio::sync::Mutex<()>>,
    /// One scheduled backup job at a time so the heartbeat tick stays free.
    backup_sched: Arc<tokio::sync::Mutex<()>>,
    /// One scheduled snapshot job at a time so the heartbeat tick stays free.
    snap_sched: Arc<tokio::sync::Mutex<()>>,
    /// Cap concurrent guest starts. Terraform `-parallelism` can fire many
    /// clone+start calls at once; each qemu boot storms disk/RAM and has
    /// crashed the appliance when 8–10 guests started together.
    start_gate: Arc<tokio::sync::Semaphore>,
    config: HostConfig,
    /// Runtime-editable notify settings (synced to config.toml on save).
    notify: Arc<Mutex<NotifyConfig>>,
    config_path: PathBuf,
    data_dir: std::path::PathBuf,
    started_at: Instant,
    autostarted: Arc<Mutex<HashSet<VmId>>>,
    created_this_boot: Arc<Mutex<HashSet<VmId>>>,
    /// Guests that were Running when the hypervisor process disappeared
    /// (host reboot / daemon restart). Restored even if `autostart` is unset.
    restore_on_boot: Arc<Mutex<HashSet<VmId>>>,
    metrics: Arc<MetricsCache>,
    /// Last-known online flag per node (for `node.offline` edge detection).
    node_online: Arc<Mutex<HashMap<NodeId, bool>>>,
    /// Destination QEMU processes waiting for a live migration to finish.
    incoming: Arc<Mutex<HashMap<VmId, VmRecord>>>,
    /// Tie-break lease when this node is the configured witness.
    witness_lease: Arc<Mutex<cluster::WitnessLease>>,
}

/// How to snapshot a volume that a running guest still has open.
#[derive(Debug)]
pub(crate) enum RunningSnapshot {
    /// `rbd snap` or `zfs snapshot`. Both work while the guest is running.
    Storage,
    /// QEMU internal snapshot of this drive id.
    Qemu {
        device: String,
    },
    Refuse(&'static str),
}

pub(crate) fn running_snapshot_plan(
    backend: StorageBackend,
    format: VolumeFormat,
    driver: DriverKind,
    device: Option<String>,
) -> RunningSnapshot {
    match backend {
        StorageBackend::Rbd | StorageBackend::Zfs => RunningSnapshot::Storage,
        StorageBackend::Replica => {
            if format != VolumeFormat::Qcow2 {
                return RunningSnapshot::Refuse(
                    "raw disks cannot be snapshotted while a guest is running",
                );
            }
            if driver != DriverKind::Qemu {
                return RunningSnapshot::Refuse("live snapshot requires the qemu driver");
            }
            match device {
                Some(device) => RunningSnapshot::Qemu { device },
                None => RunningSnapshot::Refuse("volume is not a disk on the running guest"),
            }
        }
    }
}

/// Trimmed placement group. Empty means the guest has no group.
fn placement_group(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

impl Service {
    pub fn new(
        vmm: VmmBackend,
        store: Store,
        volumes: VolumePool,
        networks: NetworkPool,
        control: ControlStore,
        config: HostConfig,
        data_dir: std::path::PathBuf,
    ) -> Self {
        let listen = config.daemon.listen.clone();
        let notify = config.notify.clone();
        let cluster = Cluster::open(data_dir.join("state/cluster.json"), &config, &listen)
            .expect("open cluster state");
        crate::guest_ssh::ensure_identity();
        Self {
            vmm: Arc::new(vmm),
            store: Arc::new(store),
            volumes: Arc::new(volumes),
            networks: Arc::new(networks),
            control: Arc::new(control),
            cluster: Arc::new(cluster),
            console: ConsoleHub::new(),
            http: reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(2))
                .timeout(std::time::Duration::from_secs(15))
                .danger_accept_invalid_certs(true)
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
            rebuild: Arc::new(tokio::sync::Mutex::new(())),
            backup_sched: Arc::new(tokio::sync::Mutex::new(())),
            snap_sched: Arc::new(tokio::sync::Mutex::new(())),
            start_gate: Arc::new(tokio::sync::Semaphore::new(1)),
            config,
            notify: Arc::new(Mutex::new(notify)),
            config_path: data_dir.join("config.toml"),
            data_dir,
            started_at: Instant::now(),
            autostarted: Arc::new(Mutex::new(HashSet::new())),
            created_this_boot: Arc::new(Mutex::new(HashSet::new())),
            restore_on_boot: Arc::new(Mutex::new(HashSet::new())),
            metrics: Arc::new(MetricsCache::new()),
            node_online: Arc::new(Mutex::new(HashMap::new())),
            incoming: Arc::new(Mutex::new(HashMap::new())),
            witness_lease: Arc::new(Mutex::new(cluster::WitnessLease::default())),
        }
    }

    pub fn configured_peer_url(&self) -> Option<&str> {
        self.config.cluster.peer_url.as_deref()
    }

    pub fn driver(&self) -> DriverKind {
        self.vmm.kind()
    }

    pub fn authenticate(&self, token: &str) -> Result<AuthUser, DaemonError> {
        Ok(self.control.authenticate(token)?)
    }

    pub fn login(
        &self,
        username: &str,
        password: &str,
    ) -> Result<pertisk_api::TokenResponse, DaemonError> {
        Ok(self.control.login(username, password)?)
    }

    pub fn begin_task(
        &self,
        actor: &str,
        kind: &str,
        target: Option<&str>,
    ) -> Result<pertisk_api::TaskRecord, DaemonError> {
        Ok(self.control.begin_task(actor, kind, target)?)
    }

    pub fn finish_task(
        &self,
        id: &str,
        result: Result<(), String>,
    ) -> Result<pertisk_api::TaskRecord, DaemonError> {
        Ok(self.control.finish_task(id, result)?)
    }

    pub fn list_tasks(&self) -> Result<Vec<pertisk_api::TaskRecord>, DaemonError> {
        Ok(self.control.list_tasks()?)
    }

    pub fn list_audit(&self) -> Result<Vec<pertisk_api::AuditEvent>, DaemonError> {
        Ok(self.control.list_audit()?)
    }

    pub fn audit(
        &self,
        actor: &str,
        action: &str,
        target: Option<&str>,
    ) -> Result<(), DaemonError> {
        Ok(self.control.audit(actor, action, target)?)
    }

    pub fn list_users(&self) -> Result<Vec<pertisk_api::UserRecord>, DaemonError> {
        Ok(self.control.list_users()?)
    }

    pub fn create_user(
        &self,
        req: pertisk_api::CreateUserRequest,
    ) -> Result<pertisk_api::UserRecord, DaemonError> {
        Ok(self.control.create_user(req)?)
    }

    pub fn update_user(
        &self,
        id: &str,
        req: pertisk_api::UpdateUserRequest,
    ) -> Result<pertisk_api::UserRecord, DaemonError> {
        Ok(self.control.update_user(id, req)?)
    }

    pub fn delete_user(&self, id: &str) -> Result<(), DaemonError> {
        Ok(self.control.delete_user(id)?)
    }

    pub fn change_own_password(
        &self,
        user: &AuthUser,
        current_password: &str,
        new_password: &str,
        keep_token: &str,
    ) -> Result<(), DaemonError> {
        self.control
            .change_password(&user.id, current_password, new_password, Some(keep_token))?;
        let _ = self
            .control
            .audit(&user.username, "user.password", Some(&user.username));
        Ok(())
    }

    pub fn set_user_password(&self, id: &str, new_password: &str) -> Result<(), DaemonError> {
        self.control.set_password(id, new_password, None)?;
        Ok(())
    }

    pub fn host_info(&self) -> HostInfo {
        let mut info = probe_host(&self.config, self.data_dir.clone());
        info.node_id = Some(self.cluster.self_id());
        info.hostname = self.node_display_name();
        info.quorum = self.cluster.has_quorum();
        info.ssh_authorized_keys = pertisk_storage::operator_ssh_keys();
        info.daemon_uptime_secs = self.started_at.elapsed().as_secs();
        info
    }

    pub fn node_display_name(&self) -> String {
        self.cluster.self_record().name
    }

    pub fn settings(&self) -> pertisk_api::SettingsResponse {
        let notify = self
            .notify
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        pertisk_api::SettingsResponse {
            node_name: self.node_display_name(),
            notify: pertisk_api::NotifySettingsView {
                enabled: notify.enabled,
                smtp_host: notify.smtp_host,
                smtp_port: notify.smtp_port,
                smtp_tls: notify.smtp_tls.as_str().into(),
                smtp_user: notify.smtp_user,
                smtp_password: String::new(),
                smtp_password_set: !notify.smtp_password.is_empty(),
                from: notify.from,
                recipients: notify.recipients,
                events: notify.events,
            },
        }
    }

    pub fn update_settings(
        &self,
        req: pertisk_api::UpdateSettingsRequest,
    ) -> Result<pertisk_api::SettingsResponse, DaemonError> {
        if let Some(name) = req.node_name {
            let name = name.trim().to_string();
            if name.is_empty() {
                return Err(DaemonError::Peer("node_name must not be empty".into()));
            }
            self.cluster.set_self_name(name)?;
        }
        if let Some(n) = req.notify {
            let mut notify = self.notify.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(v) = n.enabled {
                notify.enabled = v;
            }
            if let Some(v) = n.smtp_host {
                notify.smtp_host = v.trim().to_string();
            }
            if let Some(v) = n.smtp_port {
                notify.smtp_port = v;
            }
            if let Some(v) = n.smtp_tls {
                notify.smtp_tls = parse_smtp_tls(&v)?;
            }
            if let Some(v) = n.smtp_user {
                notify.smtp_user = v.trim().to_string();
            }
            if let Some(v) = n.smtp_password {
                notify.smtp_password = v;
            }
            if let Some(v) = n.from {
                notify.from = v.trim().to_string();
            }
            if let Some(v) = n.recipients {
                notify.recipients = v
                    .into_iter()
                    .flat_map(|line| {
                        line.split([',', ';', '\n'])
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                    })
                    .collect();
            }
            if let Some(v) = n.events {
                notify.events = v
                    .into_iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
        }
        self.persist_settings()?;
        Ok(self.settings())
    }

    pub async fn send_test_mail(&self) -> Result<(), DaemonError> {
        let cfg = self
            .notify
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let node = self.node_display_name();
        crate::notify::send_test(&cfg, &node)
            .await
            .map_err(DaemonError::Peer)
    }

    pub fn notify_event(&self, kind: &str, subject: &str, body: &str) {
        let cfg = self
            .notify
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let node = self.node_display_name();
        let kind = kind.to_string();
        let subject = subject.to_string();
        let body = body.to_string();
        tokio::spawn(async move {
            crate::notify::send_event(&cfg, &node, &kind, &subject, &body).await;
        });
    }

    fn notify_vm(&self, kind: &str, vm: &VmRecord, detail: &str) {
        let name = &vm.spec.name;
        let subject = format!("{kind}: {name}");
        let body = format!(
            "Event: {kind}\nVM: {name}\nID: {}\nState: {}\n{detail}",
            vm.id, vm.state
        );
        self.notify_event(kind, &subject, &body);
    }

    fn persist_settings(&self) -> Result<(), DaemonError> {
        let mut cfg = if self.config_path.exists() {
            let text = std::fs::read_to_string(&self.config_path)?;
            toml::from_str::<HostConfig>(&text)?
        } else {
            self.config.clone()
        };
        cfg.notify = self
            .notify
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        cfg.cluster.node_name = Some(self.node_display_name());
        crate::save_config(&self.config_path, &cfg)
    }

    /// Emit `node.offline` when a peer transitions from online → offline.
    pub fn check_node_offline_notifications(&self) {
        let Ok(status) = self.cluster_status() else {
            return;
        };
        let mut prev = self.node_online.lock().unwrap_or_else(|e| e.into_inner());
        for m in &status.members {
            if m.id == status.self_id {
                prev.insert(m.id, true);
                continue;
            }
            let was_online = prev.get(&m.id).copied().unwrap_or(m.online);
            if was_online && !m.online {
                self.notify_event(
                    "node.offline",
                    &format!("Node offline: {}", m.name),
                    &format!(
                        "Event: node.offline\nNode: {}\nID: {}\nPeer URL: {}\n",
                        m.name, m.id, m.peer_url
                    ),
                );
            }
            prev.insert(m.id, m.online);
        }
    }

    pub async fn list_updates(&self) -> Result<UpdatesStatus, DaemonError> {
        tokio::task::spawn_blocking(crate::updates::list_updates)
            .await
            .map_err(|err| DaemonError::Apt(err.to_string()))?
            .map_err(DaemonError::Apt)
    }

    pub async fn refresh_updates(&self) -> Result<AptActionResult, DaemonError> {
        tokio::task::spawn_blocking(crate::updates::refresh)
            .await
            .map_err(|err| DaemonError::Apt(err.to_string()))?
            .map_err(DaemonError::Apt)
    }

    pub async fn upgrade_updates(&self) -> Result<AptActionResult, DaemonError> {
        tokio::task::spawn_blocking(crate::updates::upgrade)
            .await
            .map_err(|err| DaemonError::Apt(err.to_string()))?
            .map_err(DaemonError::Apt)
    }

    pub fn list_repositories(&self) -> Result<Vec<AptRepository>, DaemonError> {
        crate::updates::list_repos().map_err(DaemonError::Apt)
    }

    pub fn add_repository(&self, req: AddRepositoryRequest) -> Result<AptRepository, DaemonError> {
        crate::updates::add_repo(req).map_err(DaemonError::Apt)
    }

    pub fn set_repository(&self, req: SetRepositoryRequest) -> Result<AptRepository, DaemonError> {
        crate::updates::set_repo(req).map_err(DaemonError::Apt)
    }

    pub fn node_metrics(&self) -> Result<NodeMetrics, DaemonError> {
        let live = metrics::sample_host(&self.metrics, &self.config.storage.root);
        let self_id = self.cluster.self_id();
        let status = self.cluster_status()?;
        let me = status.members.iter().find(|m| m.id == self_id).cloned();
        let vms = self.store.list()?;
        let running: Vec<_> = vms
            .iter()
            .filter(|vm| vm.node_id == Some(self_id) && vm.state == VmState::Running)
            .collect();
        Ok(NodeMetrics {
            node_id: self_id,
            name: me.as_ref().map(|m| m.name.clone()).unwrap_or_else(|| {
                self.config
                    .cluster
                    .node_name
                    .clone()
                    .unwrap_or_else(|| "local".into())
            }),
            live,
            allocated_vcpus: running.iter().map(|vm| u32::from(vm.spec.vcpus)).sum(),
            allocated_memory_mib: running.iter().map(|vm| vm.spec.memory_mib).sum(),
            running_vms: running.len() as u32,
        })
    }

    pub fn vm_metrics(&self, id: VmId) -> Result<VmMetrics, DaemonError> {
        let vm = self.store.get(id)?;
        let volumes = self.list_volumes().unwrap_or_default();
        let live = metrics::sample_vm(&self.metrics, &vm, &volumes);
        Ok(VmMetrics {
            id: vm.id,
            state: vm.state,
            live,
            vcpus: vm.spec.vcpus,
            memory_mib: vm.spec.memory_mib,
        })
    }

    pub fn cluster_metrics(&self) -> Result<ClusterMetrics, DaemonError> {
        let local = self.node_metrics()?;
        let status = self.cluster_status()?;
        let vms = self.store.list()?;
        let mut nodes = Vec::with_capacity(status.members.len().max(1));
        for member in &status.members {
            if member.id == local.node_id {
                nodes.push(local.clone());
                continue;
            }
            let running: Vec<_> = vms
                .iter()
                .filter(|vm| vm.node_id == Some(member.id) && vm.state == VmState::Running)
                .collect();
            let mem_total = u64::from(member.memory_mib).saturating_mul(1024 * 1024);
            let mem_used = u64::from(member.used_memory_mib).saturating_mul(1024 * 1024);
            let cpu_pct = if member.cpus > 0 {
                (member.used_vcpus as f32) * 100.0 / (member.cpus as f32)
            } else {
                0.0
            };
            nodes.push(NodeMetrics {
                node_id: member.id,
                name: member.name.clone(),
                live: pertisk_types::ResourceSample {
                    cpu_pct,
                    mem_used_bytes: mem_used,
                    mem_total_bytes: mem_total,
                    disk_used_bytes: 0,
                    disk_total_bytes: 0,
                    net_rx_bps: 0,
                    net_tx_bps: 0,
                    collected_at_ms: local.live.collected_at_ms,
                },
                allocated_vcpus: running.iter().map(|vm| u32::from(vm.spec.vcpus)).sum(),
                allocated_memory_mib: running.iter().map(|vm| vm.spec.memory_mib).sum(),
                running_vms: running.len() as u32,
            });
        }
        if nodes.is_empty() {
            nodes.push(local.clone());
        }
        let mut live = local.live.clone();
        if nodes.len() > 1 {
            let cpu: f32 = nodes.iter().map(|n| n.live.cpu_pct).sum::<f32>() / nodes.len() as f32;
            live.cpu_pct = cpu;
            live.mem_used_bytes = nodes.iter().map(|n| n.live.mem_used_bytes).sum();
            live.mem_total_bytes = nodes.iter().map(|n| n.live.mem_total_bytes).sum();
            live.disk_used_bytes = nodes.iter().map(|n| n.live.disk_used_bytes).sum();
            live.disk_total_bytes = nodes.iter().map(|n| n.live.disk_total_bytes).sum();
        }
        let running_vms = vms.iter().filter(|vm| vm.state == VmState::Running).count() as u32;
        Ok(ClusterMetrics {
            live,
            nodes,
            running_vms,
            total_vms: vms.iter().filter(|vm| !vm.template).count() as u32,
        })
    }

    pub fn cluster_status(&self) -> Result<pertisk_types::ClusterStatus, DaemonError> {
        let mut status = self.cluster.status(&self.loads()?);
        status.witness = self.config.cluster.witness_url.is_some()
            && self
                .config
                .cluster
                .witness_secret
                .as_deref()
                .is_some_and(|secret| !secret.is_empty());
        Ok(status)
    }

    pub fn witness_secret_ok(&self, got: &str) -> bool {
        self.config.cluster.witness_secret.as_deref() == Some(got) && !got.is_empty()
    }

    pub fn claim_witness(&self, node_id: pertisk_types::NodeId) -> pertisk_types::WitnessGrant {
        let ttl_ms = self.cluster.offline_after_ms();
        let mut lease = self.witness_lease.lock().expect("witness lease");
        let holder = cluster::witness_claim(&mut lease, node_id, cluster::now_ms(), ttl_ms);
        pertisk_types::WitnessGrant { holder, ttl_ms }
    }

    pub fn set_ha_armed(&self, armed: bool) -> Result<pertisk_types::ClusterStatus, DaemonError> {
        self.require_quorum()?;
        self.cluster.set_ha_armed(armed)?;
        self.cluster.bump()?;
        if armed {
            tracing::info!("cluster HA armed");
        } else {
            tracing::warn!("cluster HA disarmed; failover and fencing paused");
        }
        self.cluster_status()
    }

    /// Restart-migrate running guests off a node (not Cloud Hypervisor live migrate).
    pub async fn drain_node(
        &self,
        node: Option<pertisk_types::NodeId>,
    ) -> Result<DrainResponse, DaemonError> {
        self.require_quorum()?;
        let node = node.unwrap_or_else(|| self.cluster.self_id());
        let vms = self.store.list()?;
        let mut moved = Vec::new();
        for vm in vms {
            if vm.template || vm.node_id != Some(node) || vm.state != VmState::Running {
                continue;
            }
            let dest = self.pick_node_excluding(&vm.spec, node, Some(vm.id))?;
            tracing::info!(vm = %vm.id, from = %node, to = %dest, "drain migrate");
            moved.push(self.migrate(vm.id, Some(dest)).await?);
        }
        Ok(DrainResponse {
            node_id: node,
            moved,
        })
    }

    /// One pass: spread running guests that share a placement group.
    pub async fn rebalance(&self) -> Result<RebalanceResponse, DaemonError> {
        self.require_quorum()?;
        let mut hold = Vec::new();
        let mut moved = Vec::new();
        let mut skipped = Vec::new();
        for _ in 0..64 {
            let places = self.placed_groups()?;
            let plan = cluster::rebalance_plan(&places, &self.loads()?, &hold);
            let Some(&(id, dest)) = plan.first() else {
                break;
            };
            match self.migrate(id, Some(dest)).await {
                Ok(vm) if vm.node_id == Some(dest) => moved.push(vm),
                Ok(vm) => {
                    hold.push(id);
                    let stayed = vm
                        .node_id
                        .map(|node| node.to_string())
                        .unwrap_or_else(|| "unknown".into());
                    skipped.push(format!("{id} stayed on {stayed}"));
                }
                Err(err) => {
                    hold.push(id);
                    skipped.push(format!("{id}: {err}"));
                }
            }
        }
        Ok(RebalanceResponse { moved, skipped })
    }

    fn placed_groups(&self) -> Result<Vec<cluster::PlacedGuest>, DaemonError> {
        let mut places = Vec::new();
        for vm in self.store.list()? {
            if vm.template || vm.state != VmState::Running {
                continue;
            }
            let Some(node) = vm.node_id else {
                continue;
            };
            let Some(group) = placement_group(vm.spec.group.as_deref()) else {
                continue;
            };
            places.push(cluster::PlacedGuest {
                id: vm.id,
                node,
                group,
                vcpus: u32::from(vm.spec.vcpus),
                memory_mib: vm.spec.memory_mib,
            });
        }
        Ok(places)
    }

    pub fn set_peer_url(&self, url: String) -> Result<(), DaemonError> {
        self.cluster.set_peer_url(url)
    }

    pub fn join_peer(&self) -> Option<String> {
        self.config.cluster.join.clone()
    }

    pub fn heartbeat_period(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.cluster.heartbeat_ms())
    }

    pub fn peer_secret_ok(&self, secret: &str) -> bool {
        self.cluster.check_secret(secret)
    }

    /// Stored guests only. Address discovery runs on a timer (`refresh_observed_addrs`)
    /// so the VM list and the inventory websocket stay off the ping / `ip neigh` path.
    pub fn list(&self) -> Result<Vec<VmRecord>, DaemonError> {
        self.store.list()
    }

    /// Learn DHCP addresses for running guests. Blocking (`ping`, neighbour table, guest agent).
    pub fn refresh_observed_addrs(&self) {
        let run_dir = self.config.vmm.run_dir.clone();
        let Ok(mut vms) = self.store.list() else {
            return;
        };
        if vms.iter().any(vm_needs_ip_probe) {
            for vm in &vms {
                if !vm_needs_ip_probe(vm) {
                    continue;
                }
                for nic in &vm.spec.nets {
                    if let Some(ip) = nic.ip.as_deref() {
                        pertisk_net::probe_ipv4(ip);
                    }
                }
            }
        }
        for vm in &mut vms {
            if enrich_observed_ips(vm, &run_dir) {
                let _ = self.persist_observed_nic_addrs(vm.id, &vm.spec.nets);
            }
            note_public_ipv6_on_console(vm);
        }
    }

    pub fn get(&self, id: VmId) -> Result<VmRecord, DaemonError> {
        let mut vm = self.store.get(id)?;
        if vm_needs_ip_probe(&vm) {
            for nic in &vm.spec.nets {
                if let Some(ip) = nic.ip.as_deref() {
                    pertisk_net::probe_ipv4(ip);
                }
            }
        }
        if enrich_observed_ips(&mut vm, &self.config.vmm.run_dir) {
            if let Ok(latest) = self.persist_observed_nic_addrs(vm.id, &vm.spec.nets) {
                vm = latest;
            }
        }
        note_public_ipv6_on_console(&vm);
        Ok(vm)
    }

    pub async fn create(&self, id: VmId, spec: VmSpec) -> Result<VmRecord, DaemonError> {
        self.create_guest(Some(id), spec).await
    }

    pub async fn create_guest(
        &self,
        requested: Option<VmId>,
        spec: VmSpec,
    ) -> Result<VmRecord, DaemonError> {
        self.require_quorum()?;
        let mut spec = spec;
        spec.group = placement_group(spec.group.as_deref());
        if let Some(notes) = spec.notes.take() {
            let notes = notes.trim();
            if notes.chars().count() > 500 {
                return Err(pertisk_types::TypesError::InvalidSpec(
                    "notes are limited to 500 characters".into(),
                )
                .into());
            }
            spec.notes = if notes.is_empty() {
                None
            } else {
                Some(notes.to_string())
            };
        }
        spec.validate()?;
        let dest = self.pick_node_define(&spec, None)?;
        let run_dir = self.config.vmm.run_dir.clone();
        let record = self.store.insert_unique(requested, &spec.name, |id| {
            let mut spec = spec.clone();
            if spec.serial_log.is_none() {
                spec.serial_log = Some(run_dir.join(format!("{id}.serial")));
            }
            let serial_log = spec.serial_log.clone();
            VmRecord {
                id,
                spec,
                state: VmState::Created,
                pid: None,
                api_socket: None,
                serial_log,
                console_socket: None,
                graphics_socket: None,
                last_error: None,
                node_id: Some(dest),
                template: false,
            }
        })?;
        self.created_this_boot
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(record.id);
        self.cluster.bump()?;
        self.replicate().await;
        self.notify_vm("vm.create", &record, "A new guest was defined.");
        Ok(record)
    }

    pub async fn update(&self, id: VmId, req: UpdateVmRequest) -> Result<VmRecord, DaemonError> {
        self.require_quorum()?;
        let mut vm = self.store.get(id)?;
        if req.vcpus.is_some() || req.memory_mib.is_some() {
            self.require_stopped(&vm, "resize cpu or memory")?;
        }
        if req.console_type.is_some() {
            self.require_stopped(&vm, "change console")?;
        }
        if let Some(name) = req.name {
            let name = name.trim().to_string();
            if self.store.name_taken(&name, Some(id))? {
                return Err(DaemonError::NameTaken(name));
            }
            vm.spec.name = name;
        }
        if let Some(vcpus) = req.vcpus {
            vm.spec.vcpus = vcpus;
        }
        if let Some(memory_mib) = req.memory_mib {
            vm.spec.memory_mib = memory_mib;
        }
        if let Some(ha) = req.ha {
            vm.spec.ha = ha;
        }
        if let Some(autostart) = req.autostart {
            vm.spec.autostart = autostart;
        }
        if let Some(autostart_delay) = req.autostart_delay {
            vm.spec.autostart_delay = autostart_delay;
        }
        if let Some(autostart_order) = req.autostart_order {
            vm.spec.autostart_order = autostart_order;
        }
        if let Some(group) = req.group {
            vm.spec.group = placement_group(Some(group.as_str()));
        }
        if let Some(notes) = req.notes {
            let notes = notes.trim();
            if notes.chars().count() > 500 {
                return Err(pertisk_types::TypesError::InvalidSpec(
                    "notes are limited to 500 characters".into(),
                )
                .into());
            }
            vm.spec.notes = if notes.is_empty() {
                None
            } else {
                Some(notes.to_string())
            };
        }
        if let Some(console_type) = req.console_type {
            vm.spec.console_type = console_type;
            if console_type != ConsoleType::Graphics {
                vm.graphics_socket = None;
            }
        }
        vm.spec.validate()?;
        self.store.upsert(vm.clone())?;
        self.cluster.bump()?;
        self.replicate().await;
        Ok(vm)
    }

    pub fn list_templates(&self) -> Result<Vec<VmRecord>, DaemonError> {
        Ok(self.list()?.into_iter().filter(|vm| vm.template).collect())
    }

    pub async fn convert_to_template(&self, id: VmId) -> Result<VmRecord, DaemonError> {
        self.require_quorum()?;
        let mut vm = self.store.get(id)?;
        if vm.template {
            return Ok(vm);
        }
        self.require_stopped(&vm, "convert to template")?;
        vm.template = true;
        vm.spec.autostart = false;
        vm.spec.ha = false;
        vm.spec.backup = None;
        vm.spec.snapshot = None;
        self.store.upsert(vm.clone())?;
        self.cluster.bump()?;
        self.replicate().await;
        Ok(vm)
    }

    pub fn list_vm_backups(&self, id: VmId) -> Result<Vec<VmBackupRecord>, DaemonError> {
        let _ = self.store.get(id)?;
        let mut list = self
            .load_backups()?
            .into_iter()
            .filter(|b| b.vm_id == id)
            .collect::<Vec<_>>();
        list.sort_by(|a, b| b.created_unix.cmp(&a.created_unix).then(b.id.cmp(&a.id)));
        Ok(list)
    }

    pub async fn create_vm_backup(
        &self,
        id: VmId,
        req: CreateVmBackupRequest,
    ) -> Result<VmBackupRecord, DaemonError> {
        let vm = self.store.get(id)?;
        self.require_not_template(&vm, "backup")?;
        self.require_stopped(&vm, "backup")?;

        let mut sources = Vec::new();
        for disk in vm.spec.disks.iter().filter(|d| !d.cdrom) {
            let Some(volume_id) = disk.volume_id else {
                continue;
            };
            let vol = self.volumes.get_volume(volume_id)?;
            if vol.backend.external() {
                return Err(pertisk_types::TypesError::InvalidSpec(format!(
                    "{} volumes cannot be backed up with the local export path yet",
                    vol.backend
                ))
                .into());
            }
            if !vol.path.is_file() {
                return Err(pertisk_types::TypesError::InvalidSpec(format!(
                    "volume {} has no local image to export",
                    vol.name
                ))
                .into());
            }
            sources.push(vol);
        }
        if sources.is_empty() {
            return Err(pertisk_types::TypesError::InvalidSpec(
                "guest has no disks to back up".into(),
            )
            .into());
        }
        let notes = if let Some(notes) = req.notes {
            let notes = notes.trim();
            if notes.chars().count() > 500 {
                return Err(pertisk_types::TypesError::InvalidSpec(
                    "notes are limited to 500 characters".into(),
                )
                .into());
            }
            if notes.is_empty() {
                None
            } else {
                Some(notes.to_string())
            }
        } else {
            None
        };

        let backup_id = uuid::Uuid::new_v4().to_string();
        let created_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let name = format!("{}-{}", vm.spec.name, &backup_id[..8.min(backup_id.len())]);
        let backup_dir = self
            .config
            .storage
            .root
            .join("backups")
            .join(id.to_string())
            .join(&backup_id);
        std::fs::create_dir_all(&backup_dir)?;

        let jobs: Vec<(VolumeRecord, PathBuf)> = sources
            .iter()
            .map(|vol| {
                let dest = backup_dir.join(format!("{}.{}", vol.id, vol.format.extension()));
                (vol.clone(), dest)
            })
            .collect();

        let volumes = Arc::clone(&self.volumes);
        let export = tokio::task::spawn_blocking(move || -> Result<(), DaemonError> {
            for (vol, dest) in &jobs {
                volumes.export_image(&vol.path, dest, vol.format)?;
            }
            Ok(())
        })
        .await
        .map_err(|err| {
            DaemonError::Storage(StorageError::Message(format!(
                "backup export task failed: {err}"
            )))
        })?;
        if let Err(err) = export {
            let _ = std::fs::remove_dir_all(&backup_dir);
            return Err(err);
        }

        let mut disks = Vec::new();
        let mut size_bytes = 0u64;
        for vol in &sources {
            let path = backup_dir.join(format!("{}.{}", vol.id, vol.format.extension()));
            let file_size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            size_bytes = size_bytes.saturating_add(file_size);
            disks.push(VmBackupDisk {
                volume_id: vol.id,
                name: vol.name.clone(),
                path,
                size_bytes: file_size,
            });
        }

        let record = VmBackupRecord {
            id: backup_id,
            vm_id: id,
            name,
            created_unix,
            size_bytes,
            disks,
            notes,
        };
        let mut all = self.load_backups()?;
        all.push(record.clone());
        self.save_backups(&all)?;
        Ok(record)
    }

    pub fn delete_vm_backup(&self, id: VmId, backup_id: &str) -> Result<(), DaemonError> {
        let _ = self.store.get(id)?;
        let mut all = self.load_backups()?;
        let Some(idx) = all.iter().position(|b| b.vm_id == id && b.id == backup_id) else {
            return Err(DaemonError::BackupNotFound(backup_id.to_string()));
        };
        let removed = all.remove(idx);
        self.save_backups(&all)?;
        let dir = self
            .config
            .storage
            .root
            .join("backups")
            .join(id.to_string())
            .join(backup_id);
        let _ = std::fs::remove_dir_all(&dir);
        // Also remove any legacy paths recorded on disk entries.
        for disk in removed.disks {
            if disk.path.exists() {
                let _ = std::fs::remove_file(&disk.path);
            }
        }
        Ok(())
    }

    /// Rename a backup and/or set or clear its operator note. The on-disk id stays put.
    pub fn update_vm_backup(
        &self,
        id: VmId,
        backup_id: &str,
        req: UpdateVmBackupRequest,
    ) -> Result<VmBackupRecord, DaemonError> {
        let _ = self.store.get(id)?;
        let mut all = self.load_backups()?;
        if !all.iter().any(|b| b.vm_id == id && b.id == backup_id) {
            return Err(DaemonError::BackupNotFound(backup_id.to_string()));
        }
        let new_name = if let Some(name) = req.name {
            let name = name.trim().to_string();
            if name.is_empty() {
                return Err(pertisk_types::TypesError::InvalidSpec(
                    "backup name is required".into(),
                )
                .into());
            }
            if name.chars().count() > 128 {
                return Err(pertisk_types::TypesError::InvalidSpec(
                    "backup name is limited to 128 characters".into(),
                )
                .into());
            }
            if all
                .iter()
                .any(|b| b.vm_id == id && b.id != backup_id && b.name == name)
            {
                return Err(DaemonError::NameTaken(name));
            }
            Some(name)
        } else {
            None
        };
        let record = all
            .iter_mut()
            .find(|b| b.vm_id == id && b.id == backup_id)
            .expect("backup present");
        if let Some(name) = new_name {
            record.name = name;
        }
        if let Some(notes) = req.notes {
            let notes = notes.trim();
            if notes.chars().count() > 500 {
                return Err(pertisk_types::TypesError::InvalidSpec(
                    "notes are limited to 500 characters".into(),
                )
                .into());
            }
            record.notes = if notes.is_empty() {
                None
            } else {
                Some(notes.to_string())
            };
        }
        let out = record.clone();
        self.save_backups(&all)?;
        Ok(out)
    }

    /// Copy a stopped guest's backup images back onto the local disks that are still attached.
    pub async fn restore_vm_backup(
        &self,
        id: VmId,
        backup_id: &str,
    ) -> Result<VmBackupRecord, DaemonError> {
        let vm = self.store.get(id)?;
        self.require_not_template(&vm, "restore")?;
        self.require_stopped(&vm, "restore")?;
        let backup = self
            .load_backups()?
            .into_iter()
            .find(|item| item.vm_id == id && item.id == backup_id)
            .ok_or_else(|| DaemonError::BackupNotFound(backup_id.to_string()))?;
        if backup.disks.is_empty() {
            return Err(
                pertisk_types::TypesError::InvalidSpec("backup has no disks".into()).into(),
            );
        }

        let mut jobs = Vec::new();
        for disk in &backup.disks {
            if !disk.path.is_file() {
                return Err(pertisk_types::TypesError::InvalidSpec(format!(
                    "backup image for {} is missing",
                    disk.name
                ))
                .into());
            }
            let attached = vm
                .spec
                .disks
                .iter()
                .any(|spec| !spec.cdrom && spec.volume_id == Some(disk.volume_id));
            if !attached {
                return Err(pertisk_types::TypesError::InvalidSpec(format!(
                    "backup disk {} is not attached to this guest",
                    disk.name
                ))
                .into());
            }
            self.require_volume_idle(disk.volume_id, "restore")?;
            let vol = self.volumes.get_volume(disk.volume_id)?;
            if vol.backend.external() {
                return Err(pertisk_types::TypesError::InvalidSpec(format!(
                    "{} volumes cannot be restored from a local backup",
                    vol.backend
                ))
                .into());
            }
            jobs.push((disk.path.clone(), vol));
        }

        let volume_ids: Vec<VolumeId> = jobs.iter().map(|(_, vol)| vol.id).collect();
        let volumes = Arc::clone(&self.volumes);
        let restored = tokio::task::spawn_blocking(move || -> Result<(), DaemonError> {
            for (src, vol) in &jobs {
                let tmp = vol
                    .path
                    .with_extension(format!("{}.restore", vol.format.extension()));
                if let Err(err) = volumes.export_image(src, &tmp, vol.format) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(err.into());
                }
                if let Err(err) = std::fs::rename(&tmp, &vol.path) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(DaemonError::Storage(StorageError::Message(format!(
                        "replace {}: {err}",
                        vol.path.display()
                    ))));
                }
            }
            Ok(())
        })
        .await
        .map_err(|err| {
            DaemonError::Storage(StorageError::Message(format!(
                "backup restore task failed: {err}"
            )))
        })?;
        restored?;

        for volume_id in volume_ids {
            let record = self.volumes.get_volume(volume_id)?;
            self.sync_volume_replicas(&record).await;
        }
        self.cluster.bump()?;
        self.replicate().await;
        Ok(backup)
    }

    pub async fn set_backup_schedule(
        &self,
        id: VmId,
        req: SetBackupScheduleRequest,
    ) -> Result<VmRecord, DaemonError> {
        self.require_quorum()?;
        let mut vm = self.store.get(id)?;
        self.require_not_template(&vm, "set backup schedule")?;
        if req.interval_hours == 0 {
            return Err(pertisk_types::TypesError::InvalidSpec(
                "backup interval_hours must be >= 1".into(),
            )
            .into());
        }
        let last_run_unix = vm
            .spec
            .backup
            .as_ref()
            .map(|sched| sched.last_run_unix)
            .unwrap_or(0);
        vm.spec.backup = Some(VmBackupSchedule {
            enabled: req.enabled,
            interval_hours: req.interval_hours,
            keep: req.keep,
            last_run_unix,
        });
        vm.spec.validate()?;
        self.store.upsert(vm.clone())?;
        self.cluster.bump()?;
        self.replicate().await;
        Ok(vm)
    }

    pub async fn clear_backup_schedule(&self, id: VmId) -> Result<VmRecord, DaemonError> {
        self.require_quorum()?;
        let mut vm = self.store.get(id)?;
        self.require_not_template(&vm, "clear backup schedule")?;
        vm.spec.backup = None;
        self.store.upsert(vm.clone())?;
        self.cluster.bump()?;
        self.replicate().await;
        Ok(vm)
    }

    fn prune_vm_backups(&self, id: VmId, keep: u32) -> Result<(), DaemonError> {
        if keep == 0 {
            return Ok(());
        }
        let list = self.list_vm_backups(id)?;
        for backup in list.into_iter().skip(keep as usize) {
            self.delete_vm_backup(id, &backup.id)?;
        }
        Ok(())
    }

    /// Run at most one due scheduled backup. Skips running guests so last_run stays due.
    pub async fn run_due_backup_schedules(&self) {
        if !self.cluster.has_quorum() {
            return;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let self_id = self.cluster.self_id();
        let Ok(vms) = self.list() else {
            return;
        };
        let mut due: Vec<(VmId, u64)> = Vec::new();
        for vm in vms {
            if vm.template || vm.state == VmState::Running {
                continue;
            }
            if vm.node_id != Some(self_id) {
                continue;
            }
            let Some(sched) = vm.spec.backup.as_ref() else {
                continue;
            };
            if !sched.enabled || sched.interval_hours == 0 {
                continue;
            }
            let interval = u64::from(sched.interval_hours).saturating_mul(3600);
            let elapsed = now.saturating_sub(sched.last_run_unix);
            if sched.last_run_unix > 0 && elapsed < interval {
                continue;
            }
            due.push((vm.id, elapsed));
        }
        due.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let Some((id, _)) = due.into_iter().next() else {
            return;
        };
        let keep = self
            .get(id)
            .ok()
            .and_then(|vm| vm.spec.backup.map(|s| s.keep))
            .unwrap_or(0);
        match self
            .create_vm_backup(
                id,
                CreateVmBackupRequest {
                    notes: Some("scheduled".into()),
                },
            )
            .await
        {
            Ok(_) => {
                if let Ok(mut vm) = self.get(id) {
                    if let Some(sched) = vm.spec.backup.as_mut() {
                        sched.last_run_unix = now;
                    }
                    let _ = self.store.upsert(vm);
                    let _ = self.cluster.bump();
                }
                if let Err(err) = self.prune_vm_backups(id, keep) {
                    tracing::warn!(%id, error = %err, "scheduled backup prune failed");
                }
                self.replicate().await;
            }
            Err(err) => {
                tracing::debug!(%id, error = %err, "scheduled backup skipped");
            }
        }
    }

    pub async fn set_snapshot_schedule(
        &self,
        id: VmId,
        req: SetSnapshotScheduleRequest,
    ) -> Result<VmRecord, DaemonError> {
        self.require_quorum()?;
        let mut vm = self.store.get(id)?;
        self.require_not_template(&vm, "set snapshot schedule")?;
        if req.interval_hours == 0 {
            return Err(pertisk_types::TypesError::InvalidSpec(
                "snapshot interval_hours must be >= 1".into(),
            )
            .into());
        }
        let last_run_unix = vm
            .spec
            .snapshot
            .as_ref()
            .map(|sched| sched.last_run_unix)
            .unwrap_or(0);
        vm.spec.snapshot = Some(VmSnapshotSchedule {
            enabled: req.enabled,
            interval_hours: req.interval_hours,
            keep: req.keep,
            last_run_unix,
        });
        vm.spec.validate()?;
        self.store.upsert(vm.clone())?;
        self.cluster.bump()?;
        self.replicate().await;
        Ok(vm)
    }

    pub async fn clear_snapshot_schedule(&self, id: VmId) -> Result<VmRecord, DaemonError> {
        self.require_quorum()?;
        let mut vm = self.store.get(id)?;
        self.require_not_template(&vm, "clear snapshot schedule")?;
        vm.spec.snapshot = None;
        self.store.upsert(vm.clone())?;
        self.cluster.bump()?;
        self.replicate().await;
        Ok(vm)
    }

    /// Run due snapshot schedules until one guest succeeds. A guest that cannot
    /// snapshot right now stays due and does not block the next guest.
    pub async fn run_due_snapshot_schedules(&self) {
        if !self.cluster.has_quorum() {
            return;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let self_id = self.cluster.self_id();
        let Ok(vms) = self.list() else {
            return;
        };
        let mut due: Vec<(VmId, u64)> = Vec::new();
        for vm in vms {
            if vm.template || vm.node_id != Some(self_id) {
                continue;
            }
            let Some(sched) = vm.spec.snapshot.as_ref() else {
                continue;
            };
            if !sched.enabled || sched.interval_hours == 0 {
                continue;
            }
            let interval = u64::from(sched.interval_hours).saturating_mul(3600);
            let elapsed = now.saturating_sub(sched.last_run_unix);
            if sched.last_run_unix > 0 && elapsed < interval {
                continue;
            }
            due.push((vm.id, elapsed));
        }
        due.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        for (id, _) in due.into_iter().take(8) {
            match self.snapshot_guest_scheduled(id, now).await {
                Ok(()) => return,
                Err(err) => {
                    tracing::debug!(%id, error = %err, "scheduled snapshot skipped");
                }
            }
        }
    }

    async fn snapshot_guest_scheduled(&self, id: VmId, now: u64) -> Result<(), DaemonError> {
        let vm = self.get(id)?;
        let keep = vm
            .spec
            .snapshot
            .as_ref()
            .map(|sched| sched.keep)
            .unwrap_or(0);
        let volumes: Vec<VolumeId> = vm
            .spec
            .disks
            .iter()
            .filter(|disk| !disk.cdrom)
            .filter_map(|disk| disk.volume_id)
            .collect();
        if volumes.is_empty() {
            return Err(StorageError::Message("guest has no disks to snapshot".into()).into());
        }
        let name = format!("sched-{now}");
        for volume_id in volumes {
            let record = self.volumes.get_volume(volume_id)?;
            if record.snapshots.iter().any(|snap| snap.name == name) {
                continue;
            }
            self.snapshot_volume(
                volume_id,
                SnapshotRequest {
                    name: name.clone(),
                    notes: None,
                },
            )
            .await?;
        }
        if let Ok(mut vm) = self.get(id) {
            if let Some(sched) = vm.spec.snapshot.as_mut() {
                sched.last_run_unix = now;
            }
            let _ = self.store.upsert(vm);
            let _ = self.cluster.bump();
        }
        if let Err(err) = self.prune_scheduled_snapshots(id, keep).await {
            tracing::warn!(%id, error = %err, "scheduled snapshot prune failed");
        }
        self.replicate().await;
        Ok(())
    }

    async fn prune_scheduled_snapshots(&self, id: VmId, keep: u32) -> Result<(), DaemonError> {
        if keep == 0 {
            return Ok(());
        }
        let vm = self.get(id)?;
        let mut names: Vec<(String, u64)> = Vec::new();
        for disk in vm.spec.disks.iter().filter(|disk| !disk.cdrom) {
            let Some(volume_id) = disk.volume_id else {
                continue;
            };
            let record = self.volumes.get_volume(volume_id)?;
            for snap in record.snapshots {
                if !snap.name.starts_with("sched-") {
                    continue;
                }
                if let Some(existing) = names.iter_mut().find(|(name, _)| name == &snap.name) {
                    existing.1 = existing.1.max(snap.created_unix);
                } else {
                    names.push((snap.name, snap.created_unix));
                }
            }
        }
        names.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.cmp(&a.0)));
        for (name, _) in names.into_iter().skip(keep as usize) {
            self.delete_named_snapshot(&vm, &name).await?;
        }
        Ok(())
    }

    async fn delete_named_snapshot(&self, vm: &VmRecord, name: &str) -> Result<(), DaemonError> {
        for disk in vm.spec.disks.iter().filter(|disk| !disk.cdrom) {
            let Some(volume_id) = disk.volume_id else {
                continue;
            };
            let record = self.volumes.get_volume(volume_id)?;
            if !record.snapshots.iter().any(|snap| snap.name == name) {
                continue;
            }
            let live_qcow = vm.state == VmState::Running
                && record.backend == StorageBackend::Replica
                && record.format == VolumeFormat::Qcow2
                && record
                    .snapshots
                    .iter()
                    .any(|snap| snap.name == name && snap.path.is_none());
            if live_qcow {
                if let Some(device) = pertisk_vmm::disk_device_id(&vm.spec, volume_id) {
                    if self
                        .vmm
                        .snapshot_delete_internal(vm, &device, name)
                        .await
                        .is_ok()
                    {
                        self.volumes.forget_snapshot(volume_id, name)?;
                        continue;
                    }
                }
            }
            self.volumes.delete_snapshot(volume_id, name)?;
        }
        Ok(())
    }

    /// Remove one snapshot name from every disk on this guest. A named snapshot stays until this runs.
    pub async fn delete_vm_snapshot(&self, id: VmId, name: &str) -> Result<(), DaemonError> {
        self.require_quorum()?;
        let name = name.trim();
        if name.is_empty() {
            return Err(StorageError::Message("snapshot name is required".into()).into());
        }
        let vm = self.get(id)?;
        let found = vm.spec.disks.iter().filter(|disk| !disk.cdrom).any(|disk| {
            disk.volume_id.is_some_and(|volume_id| {
                self.volumes
                    .get_volume(volume_id)
                    .ok()
                    .is_some_and(|record| record.snapshots.iter().any(|snap| snap.name == name))
            })
        });
        if !found {
            return Err(StorageError::SnapshotNotFound(name.to_string()).into());
        }
        self.delete_named_snapshot(&vm, name).await?;
        self.cluster.bump()?;
        self.replicate().await;
        Ok(())
    }

    /// Update the description on a named snapshot across every disk that has it.
    pub async fn update_vm_snapshot(
        &self,
        id: VmId,
        name: &str,
        req: UpdateSnapshotRequest,
    ) -> Result<Vec<VolumeRecord>, DaemonError> {
        self.require_quorum()?;
        let name = name.trim();
        if name.is_empty() {
            return Err(StorageError::Message("snapshot name is required".into()).into());
        }
        let Some(notes) = req.notes else {
            // Nothing to change — return current disks that carry this snapshot.
            let vm = self.get(id)?;
            let mut out = Vec::new();
            for disk in vm.spec.disks.iter().filter(|disk| !disk.cdrom) {
                let Some(volume_id) = disk.volume_id else {
                    continue;
                };
                let record = self.volumes.get_volume(volume_id)?;
                if record.snapshots.iter().any(|snap| snap.name == name) {
                    out.push(record);
                }
            }
            if out.is_empty() {
                return Err(StorageError::SnapshotNotFound(name.to_string()).into());
            }
            return Ok(out);
        };
        let vm = self.get(id)?;
        let mut volume_ids = Vec::new();
        for disk in vm.spec.disks.iter().filter(|disk| !disk.cdrom) {
            let Some(volume_id) = disk.volume_id else {
                continue;
            };
            let record = self.volumes.get_volume(volume_id)?;
            if record.snapshots.iter().any(|snap| snap.name == name) {
                volume_ids.push(volume_id);
            }
        }
        if volume_ids.is_empty() {
            return Err(StorageError::SnapshotNotFound(name.to_string()).into());
        }
        let mut out = Vec::new();
        for volume_id in volume_ids {
            out.push(
                self.volumes
                    .set_snapshot_notes(volume_id, name, Some(notes.clone()))?,
            );
        }
        self.cluster.bump()?;
        self.replicate().await;
        Ok(out)
    }

    /// Snapshot every non-CD disk under one name. A description is stored with each disk.
    pub async fn create_vm_snapshot(
        &self,
        id: VmId,
        req: CreateVmSnapshotRequest,
    ) -> Result<Vec<VolumeRecord>, DaemonError> {
        self.require_quorum()?;
        let name = req.name.trim().to_string();
        if name.is_empty() {
            return Err(StorageError::Message("snapshot name is required".into()).into());
        }
        let vm = self.get(id)?;
        self.require_not_template(&vm, "snapshot")?;
        let volumes: Vec<VolumeId> = vm
            .spec
            .disks
            .iter()
            .filter(|disk| !disk.cdrom)
            .filter_map(|disk| disk.volume_id)
            .collect();
        if volumes.is_empty() {
            return Err(StorageError::Message("guest has no disks to snapshot".into()).into());
        }
        for volume_id in &volumes {
            let record = self.volumes.get_volume(*volume_id)?;
            if record.snapshots.iter().any(|snap| snap.name == name) {
                return Err(StorageError::SnapshotExists(name).into());
            }
        }
        let mut done = Vec::new();
        for volume_id in volumes {
            match self
                .snapshot_volume(
                    volume_id,
                    SnapshotRequest {
                        name: name.clone(),
                        notes: req.notes.clone(),
                    },
                )
                .await
            {
                Ok(record) => done.push(record),
                Err(err) => {
                    for record in &done {
                        if let Err(cleanup) = self.delete_volume_snapshot(record.id, &name).await {
                            tracing::warn!(
                                volume = %record.id,
                                error = %cleanup,
                                "rolling back a partial guest snapshot failed"
                            );
                        }
                    }
                    return Err(err);
                }
            }
        }
        Ok(done)
    }

    /// Roll every disk that has this snapshot back to it. The guest must be stopped.
    pub async fn restore_vm_snapshot(&self, id: VmId, name: &str) -> Result<(), DaemonError> {
        self.require_quorum()?;
        let name = name.trim();
        if name.is_empty() {
            return Err(StorageError::Message("snapshot name is required".into()).into());
        }
        let vm = self.get(id)?;
        self.require_stopped(&vm, "restore")?;
        let mut volumes = Vec::new();
        for disk in vm.spec.disks.iter().filter(|disk| !disk.cdrom) {
            let Some(volume_id) = disk.volume_id else {
                continue;
            };
            let record = self.volumes.get_volume(volume_id)?;
            if record.snapshots.iter().any(|snap| snap.name == name) {
                volumes.push(volume_id);
            }
        }
        if volumes.is_empty() {
            return Err(StorageError::SnapshotNotFound(name.to_string()).into());
        }
        for volume_id in volumes {
            self.restore_volume(volume_id, name).await?;
        }
        Ok(())
    }

    /// New guest whose disks are a copy of this snapshot. The source guest can stay running.
    pub async fn clone_vm_from_snapshot(
        &self,
        id: VmId,
        snap: &str,
        req: CloneVmSnapshotRequest,
    ) -> Result<VmRecord, DaemonError> {
        self.require_quorum()?;
        let snap = snap.trim();
        if snap.is_empty() {
            return Err(StorageError::Message("snapshot name is required".into()).into());
        }
        let source = self.get(id)?;
        let name = req.name.trim().to_string();
        if name.is_empty() {
            return Err(pertisk_types::TypesError::InvalidSpec("name is required".into()).into());
        }
        if self.store.name_taken(&name, None)? {
            return Err(DaemonError::NameTaken(name));
        }
        let mut volumes = Vec::new();
        for disk in source.spec.disks.iter().filter(|disk| !disk.cdrom) {
            let Some(volume_id) = disk.volume_id else {
                continue;
            };
            let record = self.volumes.get_volume(volume_id)?;
            if !record.snapshots.iter().any(|item| item.name == snap) {
                return Err(StorageError::Message(format!(
                    "snapshot {snap} is missing on disk {}",
                    record.name
                ))
                .into());
            }
            volumes.push((volume_id, record.name));
        }
        if volumes.is_empty() {
            return Err(StorageError::SnapshotNotFound(snap.to_string()).into());
        }
        let mut spec = source.spec.clone();
        spec.name = name.clone();
        spec.disks = Vec::new();
        spec.nets = Vec::new();
        spec.serial_log = None;
        spec.ssh_user = None;
        if let Some(sched) = spec.backup.as_mut() {
            sched.last_run_unix = 0;
        }
        if let Some(sched) = spec.snapshot.as_mut() {
            sched.last_run_unix = 0;
        }
        spec.validate()?;
        let created = self.create_guest(req.id, spec).await?;
        if let Err(err) = self
            .finish_snapshot_clone(&source, created.id, &name, snap, &volumes)
            .await
        {
            let _ = self.destroy(created.id).await;
            return Err(err);
        }
        self.cluster.bump()?;
        self.replicate().await;
        self.get(created.id)
    }

    async fn finish_snapshot_clone(
        &self,
        source: &VmRecord,
        new_id: VmId,
        name: &str,
        snap: &str,
        volumes: &[(VolumeId, String)],
    ) -> Result<(), DaemonError> {
        for (volume_id, vol_name) in volumes {
            let vol_name = self.unique_volume_name(&format!("{name}-{vol_name}"))?;
            let cloned = self
                .clone_volume_from_snapshot(*volume_id, snap, vol_name)
                .await?;
            if let Err(err) = self.attach_disk(
                new_id,
                AttachDiskRequest {
                    volume_id: cloned.id,
                },
            ) {
                let _ = self.delete_volume(cloned.id).await;
                return Err(err);
            }
        }
        for disk in source.spec.disks.iter().filter(|disk| disk.cdrom) {
            if iso_is_cidata(disk) {
                continue;
            }
            if let Some(iso) = disk.iso_name.clone() {
                self.attach_iso(new_id, AttachIsoRequest { iso })?;
            }
        }
        for nic in &source.spec.nets {
            let Some(network_id) = nic.network_id else {
                continue;
            };
            self.attach_nic(
                new_id,
                AttachNicRequest {
                    network_id,
                    ip: None,
                    dual_stack: nic.dual_stack,
                },
            )?;
        }
        Ok(())
    }

    async fn clone_volume_from_snapshot(
        &self,
        id: VolumeId,
        snap: &str,
        name: String,
    ) -> Result<VolumeRecord, DaemonError> {
        let source = self.volumes.get_volume(id)?;
        if source.backend == StorageBackend::Rbd {
            if !Rbd::available() {
                return Err(DaemonError::Peer(
                    "Ceph RBD snapshot clone requested but the rbd CLI was not found".into(),
                ));
            }
            let rbd = Rbd::new(self.config.storage.rbd_pool.clone());
            let _ = rbd.snapshot_protect(&source.name, snap);
            rbd.clone_image(&source.name, snap, &name)?;
            let record = VolumeRecord {
                id: VolumeId::new(),
                path: PathBuf::from(rbd.image_path(&name)),
                name,
                format: VolumeFormat::Raw,
                size_bytes: source.size_bytes,
                backing_id: None,
                snapshots: vec![],
                replicas: vec![],
                replica_count: 1,
                notes: None,
                backend: StorageBackend::Rbd,
            };
            return Ok(self.volumes.put_record(record)?);
        }
        if source.backend == StorageBackend::Zfs {
            if !Zfs::available() {
                return Err(DaemonError::Peer(
                    "ZFS snapshot clone requested but the zfs CLI was not found".into(),
                ));
            }
            let zfs = Zfs::new(self.config.storage.zfs_pool.clone());
            let dataset = Zfs::dataset_from_path(&source.path)?;
            zfs.clone_dataset(&dataset, snap, &name)?;
            let record = VolumeRecord {
                id: VolumeId::new(),
                name: name.clone(),
                format: VolumeFormat::Raw,
                size_bytes: source.size_bytes,
                path: PathBuf::from(zfs.image_path(&name)),
                backing_id: None,
                snapshots: vec![],
                replicas: vec![self.cluster.self_id()],
                replica_count: 1,
                notes: None,
                backend: StorageBackend::Zfs,
            };
            return Ok(self.volumes.put_record(record)?);
        }
        let bytes = source
            .snapshots
            .iter()
            .find(|item| item.name == snap)
            .and_then(|item| item.path.as_ref())
            .and_then(|path| std::fs::metadata(path).ok())
            .map(|meta| meta.len())
            .unwrap_or(source.size_bytes);
        self.require_storage_bytes(bytes, "clone snapshot")?;
        let volumes = Arc::clone(&self.volumes);
        let snap = snap.to_string();
        let mut record =
            tokio::task::spawn_blocking(move || volumes.clone_from_snapshot(id, &snap, name))
                .await
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::Other, err.to_string()))??;
        let online = self.cluster.online_ids();
        let want = replica_want(online.len(), record.replica_count.max(1));
        record.replica_count = want;
        record.replicas = cluster::place_replicas(&online, want, Some(self.cluster.self_id()));
        record = self.volumes.put_record(record)?;
        self.ensure_replicas(&record).await;
        Ok(record)
    }

    pub async fn update_volume_snapshot(
        &self,
        id: VolumeId,
        name: &str,
        req: UpdateSnapshotRequest,
    ) -> Result<VolumeRecord, DaemonError> {
        self.require_quorum()?;
        let name = name.trim();
        if name.is_empty() {
            return Err(StorageError::Message("snapshot name is required".into()).into());
        }
        let record = if let Some(notes) = req.notes {
            self.volumes.set_snapshot_notes(id, name, Some(notes))?
        } else {
            let record = self.volumes.get_volume(id)?;
            if !record.snapshots.iter().any(|snap| snap.name == name) {
                return Err(StorageError::SnapshotNotFound(name.to_string()).into());
            }
            record
        };
        self.cluster.bump()?;
        self.replicate().await;
        Ok(record)
    }

    pub async fn delete_volume_snapshot(
        &self,
        id: VolumeId,
        name: &str,
    ) -> Result<VolumeRecord, DaemonError> {
        self.require_quorum()?;
        let name = name.trim();
        if name.is_empty() {
            return Err(StorageError::Message("snapshot name is required".into()).into());
        }
        let running = self.running_volume_users(id)?;
        if let Some(vm_id) = running.first().copied() {
            let vm = self.store.get(vm_id)?;
            let record = self.volumes.get_volume(id)?;
            if !record.snapshots.iter().any(|snap| snap.name == name) {
                return Err(StorageError::SnapshotNotFound(name.to_string()).into());
            }
            let live_qcow = record.backend == StorageBackend::Replica
                && record.format == VolumeFormat::Qcow2
                && record
                    .snapshots
                    .iter()
                    .any(|snap| snap.name == name && snap.path.is_none());
            if live_qcow {
                if let Some(device) = pertisk_vmm::disk_device_id(&vm.spec, id) {
                    if self
                        .vmm
                        .snapshot_delete_internal(&vm, &device, name)
                        .await
                        .is_ok()
                    {
                        let record = self.volumes.forget_snapshot(id, name)?;
                        self.cluster.bump()?;
                        self.replicate().await;
                        return Ok(record);
                    }
                }
            }
        }
        let record = self.volumes.delete_snapshot(id, name)?;
        self.cluster.bump()?;
        self.replicate().await;
        Ok(record)
    }

    fn backups_path(&self) -> PathBuf {
        self.data_dir.join("state/backups.json")
    }

    fn load_backups(&self) -> Result<Vec<VmBackupRecord>, DaemonError> {
        let path = self.backups_path();
        if !path.exists() {
            return Ok(Vec::new());
        }
        let text = std::fs::read_to_string(&path)?;
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        Ok(serde_json::from_str(&text)?)
    }

    fn save_backups(&self, records: &[VmBackupRecord]) -> Result<(), DaemonError> {
        let path = self.backups_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_vec_pretty(records)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        std::fs::rename(tmp, path)?;
        Ok(())
    }

    pub async fn create_template(
        &self,
        req: CreateTemplateRequest,
    ) -> Result<VmRecord, DaemonError> {
        self.require_quorum()?;
        let name = req.name.trim().to_string();
        if name.is_empty() {
            return Err(pertisk_types::TypesError::InvalidSpec("name is required".into()).into());
        }
        let spec = VmSpec {
            name,
            vcpus: req.vcpus.unwrap_or(1),
            memory_mib: req.memory_mib.unwrap_or(1024),
            kernel: None,
            cmdline: None,
            initramfs: None,
            firmware: None,
            disks: vec![],
            nets: vec![],
            serial_log: None,
            console_type: req.console_type.unwrap_or(ConsoleType::Serial),
            ha: false,
            autostart: false,
            autostart_delay: 0,
            autostart_order: 0,
            ssh_user: None,
            group: None,
            backup: None,
            snapshot: None,
            notes: req.notes,
        };
        spec.validate()?;
        let record = self.create_guest(req.id, spec).await?;
        if let Err(err) = self.attach_disk(
            record.id,
            AttachDiskRequest {
                volume_id: req.volume_id,
            },
        ) {
            let _ = self.destroy(record.id).await;
            return Err(err);
        }
        self.convert_to_template(record.id).await
    }

    pub async fn clone_vm(&self, id: VmId, req: CloneVmRequest) -> Result<VmRecord, DaemonError> {
        self.require_quorum()?;
        let source = self.store.get(id)?;
        self.require_stopped(&source, "clone")?;
        let name = req.name.trim().to_string();
        if name.is_empty() {
            return Err(pertisk_types::TypesError::InvalidSpec("name is required".into()).into());
        }
        if self.store.name_taken(&name, None)? {
            return Err(DaemonError::NameTaken(name));
        }
        let mut spec = source.spec.clone();
        spec.name = name.clone();
        spec.disks = Vec::new();
        spec.nets = Vec::new();
        spec.serial_log = None;
        spec.ssh_user = None;
        spec.autostart = req.autostart.unwrap_or(false);
        spec.ha = req.ha.unwrap_or(true);
        spec.autostart_delay = req.autostart_delay.unwrap_or(0);
        spec.autostart_order = req.autostart_order.unwrap_or(0);
        if let Some(group) = req.group.as_deref() {
            spec.group = placement_group(Some(group));
        }
        // Do not inherit the source note; apply an explicit clone note when provided.
        spec.notes = req.notes.clone();
        if let Some(sched) = spec.backup.as_mut() {
            sched.last_run_unix = 0;
        }
        if let Some(sched) = spec.snapshot.as_mut() {
            sched.last_run_unix = 0;
        }
        if let Some(vcpus) = req.vcpus {
            spec.vcpus = vcpus;
        }
        if let Some(memory_mib) = req.memory_mib {
            spec.memory_mib = memory_mib;
        }
        if req.start {
            if let Some(budget) = self.start_memory_budget_mib() {
                if spec.memory_mib > budget && budget >= 64 {
                    spec.memory_mib = budget;
                }
            }
        }
        spec.validate()?;

        let created = match self.create_guest(req.id, spec).await {
            Ok(record) => record,
            Err(err) => return Err(err),
        };
        if let Err(err) = self.finish_clone(&source, created.id, &name, &req).await {
            let _ = self.destroy(created.id).await;
            return Err(err);
        }
        self.cluster.bump()?;
        self.replicate().await;
        if req.start {
            match self.start(created.id).await {
                Ok(started) => Ok(started),
                Err(err @ (DaemonError::Capacity(_) | DaemonError::Unschedulable(_))) => {
                    let mut record = self.get(created.id)?;
                    record.last_error = Some(err.to_string());
                    self.store.upsert(record.clone())?;
                    Ok(record)
                }
                Err(err) => Err(err),
            }
        } else {
            self.get(created.id)
        }
    }

    async fn finish_clone(
        &self,
        source: &VmRecord,
        new_id: VmId,
        name: &str,
        req: &CloneVmRequest,
    ) -> Result<(), DaemonError> {
        let mut grow = req.disk_size_bytes;
        let mut os_disk: Option<std::path::PathBuf> = None;
        for disk in &source.spec.disks {
            if disk.cdrom {
                continue;
            }
            let Some(volume_id) = disk.volume_id else {
                continue;
            };
            let source_vol = self.volumes.get_volume(volume_id)?;
            let vol_name = self.unique_volume_name(&format!("{name}-{}", source_vol.name))?;
            let linked = req.linked && self.driver() != DriverKind::CloudHypervisor;
            let cloned = match self
                .clone_volume(
                    volume_id,
                    CloneVolumeRequest {
                        name: vol_name.clone(),
                        linked,
                    },
                )
                .await
            {
                Err(DaemonError::Storage(StorageError::LinkedRequiresQemu)) if linked => {
                    self.clone_volume(
                        volume_id,
                        CloneVolumeRequest {
                            name: vol_name,
                            linked: false,
                        },
                    )
                    .await?
                }
                other => other?,
            };
            let cloned = if let Some(size) = grow.take() {
                if size > cloned.size_bytes {
                    self.resize_volume(cloned.id, ResizeVolumeRequest { size_bytes: size })
                        .await?
                } else {
                    cloned
                }
            } else {
                cloned
            };
            if os_disk.is_none() {
                os_disk = Some(cloned.path.clone());
            }
            self.attach_disk(
                new_id,
                AttachDiskRequest {
                    volume_id: cloned.id,
                },
            )?;
        }
        let network_id = req
            .network_id
            .or_else(|| source.spec.nets.first().and_then(|nic| nic.network_id))
            .or_else(|| self.default_clone_network_id());
        if let Some(network_id) = network_id {
            self.attach_nic(
                new_id,
                AttachNicRequest {
                    network_id,
                    ip: req.ip.clone(),
                    dual_stack: req.dual_stack,
                },
            )?;
        }
        self.seed_cloned_guest(
            &source,
            new_id,
            name,
            os_disk.as_deref(),
            req.cloud_init.as_ref(),
        )
        .await?;
        Ok(())
    }

    async fn seed_cloned_guest(
        &self,
        source: &VmRecord,
        new_id: VmId,
        name: &str,
        os_disk: Option<&Path>,
        ci: Option<&CloudInitConfig>,
    ) -> Result<(), DaemonError> {
        let hostname = ci
            .and_then(|c| c.hostname.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(name)
            .to_string();
        let user = ci
            .and_then(|c| c.user.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                let mut hints = vec![source.spec.name.clone(), name.to_string()];
                for disk in &source.spec.disks {
                    if let Some(id) = disk.volume_id {
                        if let Ok(vol) = self.volumes.get_volume(id) {
                            hints.push(vol.name);
                        }
                    }
                }
                default_cloud_user(hints.iter().map(|s| s.as_str())).to_string()
            });
        crate::guest_ssh::ensure_identity();
        let password = ci.and_then(|c| c.password.clone());
        let keys = ci
            .map(|c| c.ssh_authorized_keys.clone())
            .unwrap_or_default();
        let userdata = ci.and_then(|c| c.userdata.clone());
        if let Some(path) = os_disk.map(Path::to_path_buf) {
            let hostname_i = hostname.clone();
            let user_i = user.clone();
            let password_i = password.clone();
            let keys_i = keys.clone();
            let net = self.cloudinit_network_for(new_id);
            let mac_i = net.as_ref().and_then(|n| n.mac.clone());
            let ipv4_i = net.as_ref().and_then(|n| n.ipv4.clone());
            let gw_i = net.as_ref().and_then(|n| n.gateway.clone());
            let prefix_i = net.as_ref().and_then(|n| n.prefix);
            tokio::task::spawn_blocking(move || {
                pertisk_storage::inject_guest_identity(
                    &path,
                    &pertisk_storage::GuestIdentity {
                        hostname: &hostname_i,
                        user: &user_i,
                        password: password_i
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty()),
                        ssh_authorized_keys: &keys_i,
                        mac: mac_i.as_deref(),
                        ipv4: ipv4_i.as_deref(),
                        gateway: gw_i.as_deref(),
                        prefix: prefix_i,
                        dual_stack: net.as_ref().is_some_and(|n| n.dual_stack),
                    },
                )
            })
            .await
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::Other, err.to_string()))??;
        }
        let iso = self.create_cloudinit_iso(CloudInitIsoRequest {
            name: format!("{name}-{new_id}-cidata.iso"),
            hostname: Some(hostname),
            user: Some(user.clone()),
            password,
            ssh_authorized_keys: keys,
            userdata,
            network: self.cloudinit_network_for(new_id),
            notes: None,
        })?;
        self.attach_iso(new_id, AttachIsoRequest { iso: iso.name })?;
        let _ = self.store.update(new_id, |vm| {
            vm.spec.ssh_user = Some(user);
        });
        Ok(())
    }

    fn restore_clone_cidata(&self, record: &mut VmRecord) -> Result<(), DaemonError> {
        if record.spec.disks.iter().any(|disk| iso_is_cidata(disk)) {
            return Ok(());
        }
        let name = format!("{}-{}-cidata.iso", record.spec.name, record.id);
        let Ok(iso) = self.volumes.get_iso(&name) else {
            return Ok(());
        };
        record.spec.disks.push(DiskSpec {
            path: iso.path,
            readonly: true,
            cdrom: true,
            volume_id: None,
            iso_name: Some(iso.name),
        });
        if record
            .spec
            .ssh_user
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
        {
            record.spec.ssh_user =
                Some(default_cloud_user(std::iter::once(record.spec.name.as_str())).to_string());
        }
        Ok(())
    }

    fn persist_observed_nic_addrs(
        &self,
        id: VmId,
        nets: &[NetSpec],
    ) -> Result<VmRecord, DaemonError> {
        self.store.update(id, |latest| {
            patch_nic_addrs(&mut latest.spec.nets, nets);
        })
    }

    fn cloudinit_network_for(&self, vm_id: VmId) -> Option<CloudInitNetwork> {
        let vm = self.store.get(vm_id).ok()?;
        let nic = vm.spec.nets.first()?;
        let net = nic.network_id.and_then(|id| self.networks.get(id).ok());
        let prefix = net.as_ref().and_then(|n| {
            n.cidr
                .split_once('/')
                .and_then(|(_, p)| p.parse::<u8>().ok())
        });
        Some(CloudInitNetwork {
            mac: nic.mac.clone(),
            ipv4: nic.ip.clone(),
            gateway: net.and_then(|n| n.gateway),
            prefix,
            dual_stack: nic.dual_stack,
        })
    }

    pub async fn start(&self, id: VmId) -> Result<VmRecord, DaemonError> {
        self.require_quorum()?;
        let mut record = self.store.get(id)?;
        self.require_not_template(&record, "start")?;
        if record.state == VmState::Running {
            return Ok(record);
        }
        let affinity = self.volume_affinity(&record.spec);
        let dest = match record.node_id {
            Some(current) if affinity.is_empty() || affinity.contains(&current) => current,
            _ => self.pick_node(&record.spec, affinity.first().copied(), Some(record.id))?,
        };
        if record.node_id != Some(dest) {
            record.node_id = Some(dest);
            self.store.upsert(record.clone())?;
        }
        if dest != self.cluster.self_id() {
            self.ensure_volumes_on_node(&record, dest).await?;
            let started = self.peer_run(dest, record).await?;
            self.store.upsert(started.clone())?;
            self.cluster.bump()?;
            self.replicate().await;
            self.notify_vm("vm.start", &started, "Guest started on a peer node.");
            return Ok(started);
        }
        let started = self.start_local(id).await?;
        self.notify_vm("vm.start", &started, "Guest started.");
        Ok(started)
    }

    pub async fn start_local(&self, id: VmId) -> Result<VmRecord, DaemonError> {
        let mut record = self.store.get(id)?;
        self.require_not_template(&record, "start")?;
        self.localize_disks(&mut record)?;
        self.restore_clone_cidata(&mut record)?;
        self.store.upsert(record.clone())?;
        match record.state {
            VmState::Created | VmState::Stopped | VmState::Failed => {}
            state => {
                return Err(pertisk_vmm::VmmError::InvalidState { state, op: "start" }.into());
            }
        }
        // Hold an owned permit for the start; release after a cooldown so the
        // HTTP /start response is not blocked for 20s (Terraform http2 timeouts).
        let start_permit = self
            .start_gate
            .clone()
            .acquire_owned()
            .await
            .expect("start_gate semaphore is never closed");
        // Re-read after waiting: another start may have changed capacity/state.
        record = self.store.get(id)?;
        self.localize_disks(&mut record)?;
        self.restore_clone_cidata(&mut record)?;
        self.store.upsert(record.clone())?;
        match record.state {
            VmState::Created | VmState::Stopped | VmState::Failed => {}
            VmState::Running => return Ok(record),
        }
        self.ensure_start_capacity(&record)?;
        if let Some(path) = record
            .serial_log
            .as_ref()
            .or(record.spec.serial_log.as_ref())
        {
            // Drop leftover ci-info from a previous guest that reused this VM id.
            let _ = std::fs::write(path, b"");
        }
        let boot_spec = self.prefer_disk_boot_spec(&self.iso_linux_boot_spec(&record.spec)?);
        for nic in &record.spec.nets {
            self.networks.ensure_host_links(nic)?;
        }
        let socket_missing = record
            .api_socket
            .as_ref()
            .map(|p| !p.exists())
            .unwrap_or(true);
        let needs_vmm = matches!(
            self.driver(),
            DriverKind::CloudHypervisor | DriverKind::Qemu
        );
        let vmm_alive = if needs_vmm {
            self.vmm.is_running(&record).await
        } else {
            true
        };
        // QEMU create is idempotent: it reuses a live QMP or reaps leftovers.
        // Do not spawn a second qemu while the first still holds the qcow2 lock.
        let recreate = if needs_vmm {
            !vmm_alive || socket_missing
        } else {
            matches!(record.state, VmState::Created | VmState::Failed)
        };
        if recreate {
            match self.vmm.create(record.id, &boot_spec).await {
                Ok(created) => {
                    record.pid = created.pid;
                    record.api_socket = created.api_socket;
                    if created.serial_log.is_some() {
                        record.serial_log = created.serial_log;
                    }
                    if created.console_socket.is_some() {
                        record.console_socket = created.console_socket;
                    }
                    if created.graphics_socket.is_some() {
                        record.graphics_socket = created.graphics_socket;
                    }
                    self.store.upsert(record.clone())?;
                }
                Err(err) => {
                    record.state = VmState::Failed;
                    record.last_error = Some(err.to_string());
                    self.store.upsert(record.clone())?;
                    self.notify_vm("vm.failed", &record, &format!("VMM create failed: {err}"));
                    return Err(err.into());
                }
            }
        }
        match self.vmm.start(&record).await {
            Ok(started) => {
                record.state = VmState::Running;
                if started.pid.is_some() {
                    record.pid = started.pid;
                }
                record.last_error = None;
                if record.node_id.is_none() {
                    record.node_id = Some(self.cluster.self_id());
                }
                self.store.upsert(record.clone())?;
                self.attach_console(&record).await;
                self.spawn_exit_watch(&record);
                self.cluster.bump()?;
                self.replicate().await;
                // QMP comes up in <1s; keep the gate held in the background so
                // the next guest does not boot immediately (disk storm / reboot).
                if matches!(
                    self.driver(),
                    DriverKind::Qemu | DriverKind::CloudHypervisor
                ) {
                    tokio::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_secs(20)).await;
                        drop(start_permit);
                    });
                }
                Ok(record)
            }
            Err(err) => {
                record.state = VmState::Failed;
                record.last_error = Some(err.to_string());
                self.store.upsert(record.clone())?;
                self.notify_vm("vm.failed", &record, &format!("VMM start failed: {err}"));
                Err(err.into())
            }
        }
    }

    pub async fn stop(&self, id: VmId) -> Result<VmRecord, DaemonError> {
        self.require_quorum()?;
        let record = self.store.get(id)?;
        self.require_not_template(&record, "stop")?;
        if let Some(dest) = record.node_id
            && dest != self.cluster.self_id()
        {
            let stopped = self.peer_stop(dest, record).await?;
            self.notify_vm("vm.stop", &stopped, "Guest stopped on a peer node.");
            return Ok(stopped);
        }
        let stopped = self.stop_local(id).await?;
        self.notify_vm("vm.stop", &stopped, "Guest stopped.");
        Ok(stopped)
    }

    pub async fn stop_local(&self, id: VmId) -> Result<VmRecord, DaemonError> {
        let mut record = self.store.get(id)?;
        self.console.drop_vm(id).await;
        if !self.vmm.is_running(&record).await {
            record.state = VmState::Stopped;
            record.pid = None;
            record.last_error = None;
            self.store.upsert(record.clone())?;
            self.cluster.bump()?;
            self.replicate().await;
            self.sync_vm_volumes(&record).await;
            return Ok(record);
        }
        self.vmm.stop(&record).await?;
        record.state = VmState::Stopped;
        record.pid = None;
        record.last_error = None;
        self.store.upsert(record.clone())?;
        self.cluster.bump()?;
        self.replicate().await;
        self.sync_vm_volumes(&record).await;
        Ok(record)
    }

    pub async fn shutdown(&self, id: VmId) -> Result<VmRecord, DaemonError> {
        self.require_quorum()?;
        let record = self.store.get(id)?;
        self.require_not_template(&record, "shutdown")?;
        if let Some(dest) = record.node_id
            && dest != self.cluster.self_id()
        {
            return self.peer_shutdown(dest, record).await;
        }
        self.shutdown_local(id).await
    }

    pub async fn shutdown_local(&self, id: VmId) -> Result<VmRecord, DaemonError> {
        let mut record = self.store.get(id)?;
        if record.state != VmState::Running {
            return Err(pertisk_vmm::VmmError::InvalidState {
                state: record.state,
                op: "shutdown",
            }
            .into());
        }
        self.console.drop_vm(id).await;
        if !self.vmm.is_running(&record).await {
            record.state = VmState::Stopped;
            record.pid = None;
            record.last_error = None;
            self.store.upsert(record.clone())?;
            self.cluster.bump()?;
            self.replicate().await;
            self.sync_vm_volumes(&record).await;
            return Ok(record);
        }
        self.vmm.shutdown(&record).await?;
        record.state = VmState::Stopped;
        record.pid = None;
        record.last_error = None;
        self.store.upsert(record.clone())?;
        self.cluster.bump()?;
        self.replicate().await;
        self.sync_vm_volumes(&record).await;
        Ok(record)
    }

    pub async fn restart(&self, id: VmId) -> Result<VmRecord, DaemonError> {
        self.require_quorum()?;
        let record = self.store.get(id)?;
        self.require_not_template(&record, "restart")?;
        if let Some(dest) = record.node_id
            && dest != self.cluster.self_id()
        {
            return self.peer_restart(dest, record).await;
        }
        self.restart_local(id).await
    }

    pub async fn restart_local(&self, id: VmId) -> Result<VmRecord, DaemonError> {
        let record = self.store.get(id)?;
        if record.state != VmState::Running {
            return Err(pertisk_vmm::VmmError::InvalidState {
                state: record.state,
                op: "restart",
            }
            .into());
        }
        match self.driver() {
            DriverKind::Qemu | DriverKind::Mock => {
                if self.driver() == DriverKind::Qemu && self.prefer_disk_recreate(&record) {
                    tracing::info!(vm = %id, "restart: disk installed — stop+start without installer ISO");
                    self.shutdown_local(id).await?;
                    return self.start_local(id).await;
                }
                self.vmm.restart(&record).await?;
                self.attach_console(&record).await;
                Ok(record)
            }
            DriverKind::CloudHypervisor => {
                self.shutdown_local(id).await?;
                self.start_local(id).await
            }
        }
    }

    pub async fn destroy(&self, id: VmId) -> Result<(), DaemonError> {
        self.require_quorum()?;
        let record = match self.store.get(id) {
            Ok(record) => record,
            Err(DaemonError::NotFound(_)) => return Ok(()),
            Err(err) => return Err(err),
        };
        let disks: Vec<VolumeId> = record
            .spec
            .disks
            .iter()
            .filter_map(|disk| disk.volume_id)
            .collect();
        let cidata: Vec<String> = record
            .spec
            .disks
            .iter()
            .filter(|disk| disk.cdrom)
            .filter_map(|disk| disk.iso_name.clone())
            .filter(|name| name.to_ascii_lowercase().contains("cidata"))
            .collect();
        if let Some(dest) = record.node_id
            && dest != self.cluster.self_id()
        {
            let _ = self.peer_drop(dest, &record).await;
        } else {
            match self.vmm.destroy(&record).await {
                Ok(()) => {}
                Err(pertisk_vmm::VmmError::NotFound(_)) => {}
                Err(err) => {
                    if self.vmm.is_running(&record).await {
                        return Err(err.into());
                    }
                    tracing::warn!(
                        vm = %id,
                        error = %err,
                        "destroy: hypervisor already gone"
                    );
                }
            }
        }
        self.console.drop_vm(id).await;
        for nic in &record.spec.nets {
            let _ = self.networks.release_nic(nic);
        }
        self.store.remove(id)?;
        for iso in cidata {
            if self.iso_users(&iso)?.is_empty() {
                let _ = self.delete_iso(&iso);
            }
        }
        for volume_id in disks {
            if !self.volume_users(volume_id)?.is_empty() || self.volume_is_backing(volume_id)? {
                continue;
            }
            let _ = self.delete_volume(volume_id).await;
        }
        self.cluster.bump()?;
        self.replicate().await;
        self.notify_vm("vm.destroy", &record, "Guest was destroyed.");
        Ok(())
    }

    pub async fn apply_run(&self, mut record: VmRecord) -> Result<VmRecord, DaemonError> {
        record.node_id = Some(self.cluster.self_id());
        if self.vmm.is_running(&record).await {
            record.state = VmState::Running;
            self.store.upsert(record.clone())?;
            return Ok(record);
        }
        record.pid = None;
        record.api_socket = None;
        record.console_socket = None;
        record.graphics_socket = None;
        let serial = self
            .config
            .vmm
            .run_dir
            .join(format!("{}.serial", record.id));
        record.serial_log = Some(serial.clone());
        record.spec.serial_log = Some(serial);
        if record.state == VmState::Running {
            record.state = VmState::Created;
        }
        self.store.upsert(record.clone())?;
        match self.vmm.destroy(&record).await {
            Ok(()) | Err(pertisk_vmm::VmmError::NotFound(_)) => {}
            Err(_) => {}
        }
        self.pull_missing_volumes(&record).await?;
        self.start_local(record.id).await
    }

    pub async fn apply_stop(&self, record: VmRecord) -> Result<VmRecord, DaemonError> {
        let id = record.id;
        self.store.upsert(record)?;
        self.stop_local(id).await
    }

    pub async fn apply_shutdown(&self, record: VmRecord) -> Result<VmRecord, DaemonError> {
        let id = record.id;
        self.store.upsert(record)?;
        self.shutdown_local(id).await
    }

    pub async fn apply_restart(&self, record: VmRecord) -> Result<VmRecord, DaemonError> {
        let id = record.id;
        self.store.upsert(record)?;
        self.restart_local(id).await
    }

    pub async fn apply_drop(&self, record: &VmRecord) -> Result<(), DaemonError> {
        self.console.drop_vm(record.id).await;
        match self.vmm.destroy(record).await {
            Ok(()) | Err(pertisk_vmm::VmmError::NotFound(_)) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    pub async fn migrate(
        &self,
        id: VmId,
        target: Option<pertisk_types::NodeId>,
    ) -> Result<VmRecord, DaemonError> {
        self.require_quorum()?;
        let mut record = self.store.get(id)?;
        self.require_not_template(&record, "migrate")?;
        let dest = if target.is_some() {
            self.pick_node_pinned(&record.spec, target)?
        } else {
            self.pick_node(&record.spec, None, Some(record.id))?
        };
        let src = record.node_id.unwrap_or(self.cluster.self_id());
        if dest == src {
            return Ok(record);
        }
        self.ensure_volumes_on_node(&record, dest).await?;
        if self.can_live_migrate(&record) {
            self.ensure_isos_on_node(&record, dest).await?;
            return self.live_migrate(&record, dest).await;
        }
        let started = self.peer_run(dest, record.clone()).await?;
        if src == self.cluster.self_id() {
            let _ = self.apply_drop(&record).await;
        } else {
            let _ = self.peer_drop(src, &record).await;
        }
        record = started;
        record.node_id = Some(dest);
        self.store.upsert(record.clone())?;
        self.cluster.bump()?;
        self.replicate().await;
        Ok(record)
    }

    /// Running QEMU guest. Ceph disks are shared. Local replica files are mirrored.
    /// A CD-ROM is included when it is an ISO in the library. ZFS zvols stay put.
    fn can_live_migrate(&self, vm: &VmRecord) -> bool {
        if vm.state != VmState::Running || self.driver() != DriverKind::Qemu {
            return false;
        }
        let mut data_disks = 0u32;
        for disk in &vm.spec.disks {
            if disk.cdrom {
                let Some(name) = disk.iso_name.as_deref() else {
                    return false;
                };
                if self.volumes.get_iso(name).is_err() {
                    return false;
                }
                continue;
            }
            data_disks += 1;
            let Some(id) = disk.volume_id else {
                return false;
            };
            let Ok(vol) = self.volumes.get_volume(id) else {
                return false;
            };
            if !matches!(vol.backend, StorageBackend::Rbd | StorageBackend::Replica) {
                return false;
            }
        }
        data_disks > 0
    }

    async fn live_migrate(
        &self,
        record: &VmRecord,
        dest: pertisk_types::NodeId,
    ) -> Result<VmRecord, DaemonError> {
        let prepared: IncomingListen = self
            .peer_json_timeout(
                dest,
                "/v1/peer/incoming",
                record,
                std::time::Duration::from_secs(45),
            )
            .await
            .map_err(|err| DaemonError::Peer(format!("live migration listen: {err}")))?;
        let url = self
            .cluster
            .member_url(dest)
            .ok_or_else(|| DaemonError::Peer(format!("unknown node {dest}")))?;
        let host = migrate_host(&url)?;
        let uri = if host.contains(':') {
            format!("tcp:[{host}]:{}", prepared.port)
        } else {
            format!("tcp:{host}:{}", prepared.port)
        };
        let boot_spec = self.prefer_disk_boot_spec(&self.iso_linux_boot_spec(&record.spec)?);
        let expected = pertisk_vmm::mirror_exports(&boot_spec);
        if expected != prepared.exports {
            let _: Result<serde_json::Value, _> = self
                .peer_json(
                    dest,
                    "/v1/peer/incoming/abort",
                    &IncomingFinish { id: record.id },
                )
                .await;
            return Err(DaemonError::Peer(
                "live migration drive layout does not match the running guest; stop and start it, then migrate again".into(),
            ));
        }
        if let Some(nbd_port) = prepared.nbd_port {
            tracing::info!(vm = %record.id, nbd_port, drives = expected.len(), "mirroring local disks");
            if let Err(err) = self
                .vmm
                .mirror_start(record, &host, nbd_port, &expected)
                .await
            {
                let _ = self.vmm.cancel_mirrors(record, &expected).await;
                let _: Result<serde_json::Value, _> = self
                    .peer_json(
                        dest,
                        "/v1/peer/incoming/abort",
                        &IncomingFinish { id: record.id },
                    )
                    .await;
                return Err(DaemonError::Peer(format!(
                    "disk mirror failed; guest is still on the source: {err}"
                )));
            }
            if let Err(err) = self
                .vmm
                .wait_mirrors(record, &expected, std::time::Duration::from_secs(600))
                .await
            {
                let _ = self.vmm.cancel_mirrors(record, &expected).await;
                let _: Result<serde_json::Value, _> = self
                    .peer_json(
                        dest,
                        "/v1/peer/incoming/abort",
                        &IncomingFinish { id: record.id },
                    )
                    .await;
                return Err(DaemonError::Peer(format!(
                    "disk mirror failed; guest is still on the source: {err}"
                )));
            }
        }
        tracing::info!(vm = %record.id, %uri, "live migration");
        if let Err(err) = self.vmm.migrate_to(record, &uri).await {
            let _ = self.vmm.cancel_mirrors(record, &expected).await;
            let _: Result<serde_json::Value, _> = self
                .peer_json(
                    dest,
                    "/v1/peer/incoming/abort",
                    &IncomingFinish { id: record.id },
                )
                .await;
            return Err(DaemonError::Peer(format!(
                "live migration failed; guest is still on the source: {err}"
            )));
        }
        if !expected.is_empty()
            && let Err(err) = self.vmm.complete_mirrors(record, &expected).await
        {
            tracing::warn!(vm = %record.id, %err, "block-job-complete after migration");
        }
        let mut started: VmRecord = self
            .peer_json(
                dest,
                "/v1/peer/incoming/finish",
                &IncomingFinish { id: record.id },
            )
            .await
            .map_err(|err| {
                DaemonError::Peer(format!("live migration landed but resume failed: {err}"))
            })?;
        if record.node_id.unwrap_or_else(|| self.cluster.self_id()) == self.cluster.self_id() {
            let _ = self.apply_drop(record).await;
        } else if let Some(src) = record.node_id {
            let _ = self.peer_drop(src, record).await;
        }
        started.node_id = Some(dest);
        started.state = VmState::Running;
        self.store.upsert(started.clone())?;
        self.cluster.bump()?;
        self.replicate().await;
        Ok(started)
    }

    pub async fn apply_incoming(
        &self,
        mut record: VmRecord,
    ) -> Result<IncomingListen, DaemonError> {
        if self.driver() != DriverKind::Qemu {
            return Err(DaemonError::Peer(
                "live migration requires the qemu driver".into(),
            ));
        }
        self.localize_disks(&mut record)?;
        for nic in &record.spec.nets {
            self.networks.ensure_host_links(nic)?;
        }
        let port = free_tcp_port()?;
        let boot_spec = self.prefer_disk_boot_spec(&self.iso_linux_boot_spec(&record.spec)?);
        let created = self
            .vmm
            .create_incoming(record.id, &boot_spec, port)
            .await?;
        record.pid = created.pid;
        record.api_socket = created.api_socket;
        if created.serial_log.is_some() {
            record.serial_log = created.serial_log;
        }
        if created.console_socket.is_some() {
            record.console_socket = created.console_socket;
        }
        if created.graphics_socket.is_some() {
            record.graphics_socket = created.graphics_socket;
        }
        let exports = pertisk_vmm::mirror_exports(&boot_spec);
        let nbd_port = if exports.is_empty() {
            None
        } else {
            let nbd_port = free_tcp_port()?;
            if let Err(err) = self.vmm.nbd_serve(&record, nbd_port, &exports).await {
                let _ = self.vmm.destroy(&record).await;
                return Err(DaemonError::Peer(format!("nbd listen: {err}")));
            }
            Some(nbd_port)
        };
        record.node_id = Some(self.cluster.self_id());
        self.incoming
            .lock()
            .expect("incoming")
            .insert(record.id, record);
        Ok(IncomingListen {
            port,
            nbd_port,
            exports,
        })
    }

    pub async fn finish_incoming(&self, id: VmId) -> Result<VmRecord, DaemonError> {
        let record = self
            .incoming
            .lock()
            .expect("incoming")
            .get(&id)
            .cloned()
            .ok_or_else(|| DaemonError::Peer(format!("no incoming migration for {id}")))?;
        let _ = self.vmm.nbd_stop(&record).await;
        if let Err(err) = self.vmm.start(&record).await {
            self.incoming.lock().expect("incoming").remove(&id);
            let _ = self.vmm.destroy(&record).await;
            return Err(err.into());
        }
        let mut record = self
            .incoming
            .lock()
            .expect("incoming")
            .remove(&id)
            .unwrap_or(record);
        record.state = VmState::Running;
        record.node_id = Some(self.cluster.self_id());
        record.last_error = None;
        self.store.upsert(record.clone())?;
        self.attach_console(&record).await;
        self.spawn_exit_watch(&record);
        self.cluster.bump()?;
        self.replicate().await;
        Ok(record)
    }

    pub async fn abort_incoming(&self, id: VmId) -> Result<(), DaemonError> {
        let Some(record) = self.incoming.lock().expect("incoming").remove(&id) else {
            return Ok(());
        };
        let _ = self.vmm.destroy(&record).await;
        Ok(())
    }

    pub fn list_volumes(&self) -> Result<Vec<VolumeRecord>, DaemonError> {
        Ok(self.volumes.list_volumes()?)
    }

    pub fn get_volume(&self, id: VolumeId) -> Result<VolumeRecord, DaemonError> {
        Ok(self.volumes.get_volume(id)?)
    }

    pub async fn create_volume(
        &self,
        req: CreateVolumeRequest,
    ) -> Result<VolumeRecord, DaemonError> {
        self.require_quorum()?;
        let backend = req.backend.unwrap_or(self.config.storage.backend);
        if backend == StorageBackend::Rbd {
            if !Rbd::available() {
                return Err(DaemonError::Peer(
                    "Ceph RBD volume requested but the rbd CLI was not found".into(),
                ));
            }
            let rbd = Rbd::new(self.config.storage.rbd_pool.clone());
            rbd.create_image(&req.name, req.size_bytes)?;
            let record = VolumeRecord {
                id: VolumeId::new(),
                name: req.name.clone(),
                format: req.format,
                size_bytes: req.size_bytes,
                path: rbd.image_path(&req.name).into(),
                backing_id: None,
                snapshots: vec![],
                replicas: vec![],
                replica_count: 1,
                notes: None,
                backend: StorageBackend::Rbd,
            };
            let record = self.volumes.put_record(record)?;
            let record = match req.notes {
                Some(notes) => self.volumes.set_volume_notes(record.id, Some(notes))?,
                None => record,
            };
            self.cluster.bump()?;
            self.replicate().await;
            return Ok(record);
        }
        if backend == StorageBackend::Zfs {
            if !Zfs::available() {
                return Err(DaemonError::Peer(
                    "ZFS volume requested but the zfs CLI was not found".into(),
                ));
            }
            let zfs = Zfs::new(self.config.storage.zfs_pool.clone());
            zfs.create_zvol(&req.name, req.size_bytes)?;
            let record = VolumeRecord {
                id: VolumeId::new(),
                name: req.name.clone(),
                format: VolumeFormat::Raw,
                size_bytes: req.size_bytes,
                path: zfs.image_path(&req.name).into(),
                backing_id: None,
                snapshots: vec![],
                replicas: vec![self.cluster.self_id()],
                replica_count: 1,
                notes: None,
                backend: StorageBackend::Zfs,
            };
            let record = self.volumes.put_record(record)?;
            let record = match req.notes {
                Some(notes) => self.volumes.set_volume_notes(record.id, Some(notes))?,
                None => record,
            };
            self.cluster.bump()?;
            self.replicate().await;
            return Ok(record);
        }
        self.require_storage_bytes(0, "create volume")?;
        let mut record = self.volumes.create_volume(req.clone())?;
        let online = self.cluster.online_ids();
        let configured = req
            .replicas
            .unwrap_or(self.config.storage.replica_count)
            .max(1);
        let want = replica_want(online.len(), configured);
        record.replica_count = want;
        record.replicas = cluster::place_replicas(&online, want, Some(self.cluster.self_id()));
        record.backend = StorageBackend::Replica;
        record = self.volumes.put_record(record)?;
        self.ensure_replicas(&record).await;
        self.cluster.bump()?;
        self.replicate().await;
        Ok(record)
    }

    pub async fn update_volume(
        &self,
        id: VolumeId,
        req: UpdateVolumeRequest,
    ) -> Result<VolumeRecord, DaemonError> {
        self.require_quorum()?;
        let record = if let Some(notes) = req.notes {
            self.volumes.set_volume_notes(id, Some(notes))?
        } else {
            self.volumes.get_volume(id)?
        };
        self.cluster.bump()?;
        self.replicate().await;
        Ok(record)
    }

    /// Streamed qcow2/raw image → inventory volume (template for clone).
    /// `backend` overrides the host default. `None` keeps the host default.
    pub async fn import_volume(
        &self,
        name: String,
        format: VolumeFormat,
        source: std::path::PathBuf,
        backend: Option<StorageBackend>,
    ) -> Result<VolumeRecord, DaemonError> {
        self.require_quorum()?;
        let backend = backend.unwrap_or(self.config.storage.backend);
        if backend == StorageBackend::Rbd && !Rbd::available() {
            return Err(DaemonError::Peer(
                "Ceph RBD volume requested but the rbd CLI was not found".into(),
            ));
        }
        if backend == StorageBackend::Zfs && !Zfs::available() {
            return Err(DaemonError::Peer(
                "ZFS volume requested but the zfs CLI was not found".into(),
            ));
        }
        let need = std::fs::metadata(&source).map(|m| m.len()).unwrap_or(0);
        self.require_storage_bytes(need, "import volume")?;
        let mut record = self.volumes.import_volume(&source, name, format)?;
        if backend == StorageBackend::Rbd {
            let (raw, drop_raw) = flatten_for_rbd(&record.path, record.format)?;
            let rbd = Rbd::new(self.config.storage.rbd_pool.clone());
            let imported = rbd.import_file(&raw, &record.name);
            if drop_raw {
                let _ = std::fs::remove_file(&raw);
            }
            if let Err(err) = imported {
                let _ = self.volumes.delete_volume(record.id);
                return Err(err.into());
            }
            let _ = std::fs::remove_file(&record.path);
            record.path = PathBuf::from(rbd.image_path(&record.name));
            record.format = VolumeFormat::Raw;
            record.backend = StorageBackend::Rbd;
            record.replicas.clear();
            record.replica_count = 1;
            record = self.volumes.put_record(record)?;
            self.cluster.bump()?;
            self.replicate().await;
            return Ok(record);
        }
        if backend == StorageBackend::Zfs {
            let (raw, drop_raw) = flatten_for_rbd(&record.path, record.format)?;
            let zfs = Zfs::new(self.config.storage.zfs_pool.clone());
            let imported = zfs.import_raw(&raw, &record.name, record.size_bytes);
            if drop_raw {
                let _ = std::fs::remove_file(&raw);
            }
            if let Err(err) = imported {
                let _ = self.volumes.delete_volume(record.id);
                return Err(err.into());
            }
            let _ = std::fs::remove_file(&record.path);
            record.path = PathBuf::from(zfs.image_path(&record.name));
            record.format = VolumeFormat::Raw;
            record.backend = StorageBackend::Zfs;
            record.replicas = vec![self.cluster.self_id()];
            record.replica_count = 1;
            record = self.volumes.put_record(record)?;
            self.cluster.bump()?;
            self.replicate().await;
            return Ok(record);
        }
        let online = self.cluster.online_ids();
        let configured = self.config.storage.replica_count.max(1);
        let want = replica_want(online.len(), configured);
        record.replica_count = want;
        record.replicas = cluster::place_replicas(&online, want, Some(self.cluster.self_id()));
        record.backend = StorageBackend::Replica;
        record = self.volumes.put_record(record)?;
        self.ensure_replicas(&record).await;
        self.cluster.bump()?;
        self.replicate().await;
        Ok(record)
    }

    pub async fn delete_volume(&self, id: VolumeId) -> Result<(), DaemonError> {
        if !self.volume_users(id)?.is_empty() {
            return Err(DaemonError::VolumeBusy(id));
        }
        let record = self.volumes.get_volume(id)?;
        for replica in &record.replicas {
            if *replica != self.cluster.self_id() {
                let _ = self.peer_delete_volume(*replica, id).await;
            }
        }
        if record.backend == StorageBackend::Rbd && Rbd::available() {
            let rbd = Rbd::new(self.config.storage.rbd_pool.clone());
            let _ = rbd.remove_image(&record.name);
        }
        if record.backend == StorageBackend::Zfs && Zfs::available() {
            if let Ok(dataset) = Zfs::dataset_from_path(&record.path) {
                let zfs = Zfs::new(self.config.storage.zfs_pool.clone());
                let _ = zfs.destroy_dataset(&dataset);
            }
        }
        self.volumes.delete_volume(id)?;
        self.cluster.bump()?;
        self.replicate().await;
        Ok(())
    }

    pub async fn rename_volume(
        &self,
        id: VolumeId,
        req: RenameVolumeRequest,
    ) -> Result<VolumeRecord, DaemonError> {
        self.require_quorum()?;
        let name = req.name.trim().to_string();
        if name.is_empty() {
            return Err(StorageError::Message("volume name is required".into()).into());
        }
        let current = self.volumes.get_volume(id)?;
        if current.name == name {
            return Ok(current);
        }
        if current.backend.external() {
            self.require_volume_idle(id, "rename")?;
        }
        let record = if current.backend == StorageBackend::Rbd {
            if !Rbd::available() {
                return Err(DaemonError::Peer(
                    "Ceph RBD rename requested but the rbd CLI was not found".into(),
                ));
            }
            let rbd = Rbd::new(self.config.storage.rbd_pool.clone());
            rbd.rename_image(&current.name, &name)?;
            let mut record = current;
            record.name = name;
            record.path = PathBuf::from(rbd.image_path(&record.name));
            self.volumes.put_record(record)?
        } else if current.backend == StorageBackend::Zfs {
            if !Zfs::available() {
                return Err(DaemonError::Peer(
                    "ZFS rename requested but the zfs CLI was not found".into(),
                ));
            }
            let zfs = Zfs::new(self.config.storage.zfs_pool.clone());
            let dataset = Zfs::dataset_from_path(&current.path)?;
            zfs.rename_dataset(&dataset, &name)?;
            let mut record = current;
            record.name = name;
            record.path = PathBuf::from(zfs.image_path(&record.name));
            self.volumes.put_record(record)?
        } else {
            self.volumes.rename_volume(id, name)?
        };
        if record.backend.external() {
            for vm_id in self.volume_users(id)? {
                let _ = self.store.update(vm_id, |vm| {
                    for disk in &mut vm.spec.disks {
                        if disk.volume_id == Some(id) {
                            disk.path = record.path.clone();
                        }
                    }
                });
            }
        }
        self.cluster.bump()?;
        self.replicate().await;
        Ok(record)
    }

    pub async fn resize_volume(
        &self,
        id: VolumeId,
        req: ResizeVolumeRequest,
    ) -> Result<VolumeRecord, DaemonError> {
        self.require_volume_idle(id, "resize")?;
        let current = self.volumes.get_volume(id)?;
        if current.backend == StorageBackend::Rbd {
            if req.size_bytes < current.size_bytes {
                return Err(StorageError::CannotShrink {
                    from: current.size_bytes,
                    to: req.size_bytes,
                }
                .into());
            }
            if req.size_bytes > current.size_bytes {
                if !Rbd::available() {
                    return Err(DaemonError::Peer(
                        "Ceph RBD resize requested but the rbd CLI was not found".into(),
                    ));
                }
                let rbd = Rbd::new(self.config.storage.rbd_pool.clone());
                rbd.resize(&current.name, req.size_bytes)?;
            }
            let mut record = current;
            record.size_bytes = req.size_bytes;
            let record = self.volumes.put_record(record)?;
            self.cluster.bump()?;
            self.replicate().await;
            return Ok(record);
        }
        if current.backend == StorageBackend::Zfs {
            if req.size_bytes < current.size_bytes {
                return Err(StorageError::CannotShrink {
                    from: current.size_bytes,
                    to: req.size_bytes,
                }
                .into());
            }
            if req.size_bytes > current.size_bytes {
                if !Zfs::available() {
                    return Err(DaemonError::Peer(
                        "ZFS resize requested but the zfs CLI was not found".into(),
                    ));
                }
                let dataset = Zfs::dataset_from_path(&current.path)?;
                let zfs = Zfs::new(self.config.storage.zfs_pool.clone());
                zfs.resize_dataset(&dataset, req.size_bytes)?;
            }
            let mut record = current;
            record.size_bytes = req.size_bytes;
            let record = self.volumes.put_record(record)?;
            self.cluster.bump()?;
            self.replicate().await;
            return Ok(record);
        }
        let record = self.volumes.resize(id, req)?;
        self.sync_volume_replicas(&record).await;
        self.cluster.bump()?;
        self.replicate().await;
        Ok(record)
    }

    pub async fn clone_volume(
        &self,
        id: VolumeId,
        req: CloneVolumeRequest,
    ) -> Result<VolumeRecord, DaemonError> {
        self.require_volume_idle(id, "clone")?;
        let source = self.volumes.get_volume(id)?;
        if source.backend == StorageBackend::Rbd {
            if !Rbd::available() {
                return Err(DaemonError::Peer(
                    "Ceph RBD clone requested but the rbd CLI was not found".into(),
                ));
            }
            let rbd = Rbd::new(self.config.storage.rbd_pool.clone());
            let name = req.name.clone();
            if req.linked {
                let snap = rbd_clone_snap(&name);
                self.volumes.snapshot(
                    id,
                    SnapshotRequest {
                        name: snap.clone(),
                        notes: None,
                    },
                )?;
                let _ = rbd.snapshot_protect(&source.name, &snap);
                rbd.clone_image(&source.name, &snap, &name)?;
            } else {
                rbd.copy_image(&source.name, &name)?;
            }
            let record = VolumeRecord {
                id: VolumeId::new(),
                name,
                format: VolumeFormat::Raw,
                size_bytes: source.size_bytes,
                path: PathBuf::from(rbd.image_path(&req.name)),
                backing_id: None,
                snapshots: vec![],
                replicas: vec![],
                replica_count: 1,
                notes: None,
                backend: StorageBackend::Rbd,
            };
            let record = self.volumes.put_record(record)?;
            self.cluster.bump()?;
            self.replicate().await;
            return Ok(record);
        }
        if source.backend == StorageBackend::Zfs {
            if !Zfs::available() {
                return Err(DaemonError::Peer(
                    "ZFS clone requested but the zfs CLI was not found".into(),
                ));
            }
            let zfs = Zfs::new(self.config.storage.zfs_pool.clone());
            let dataset = Zfs::dataset_from_path(&source.path)?;
            let name = req.name.clone();
            if req.linked {
                let snap = rbd_clone_snap(&name);
                self.volumes.snapshot(
                    id,
                    SnapshotRequest {
                        name: snap.clone(),
                        notes: None,
                    },
                )?;
                zfs.clone_dataset(&dataset, &snap, &name)?;
            } else {
                zfs.copy_dataset(&dataset, &name)?;
            }
            let record = VolumeRecord {
                id: VolumeId::new(),
                name,
                format: VolumeFormat::Raw,
                size_bytes: source.size_bytes,
                path: PathBuf::from(zfs.image_path(&req.name)),
                backing_id: None,
                snapshots: vec![],
                replicas: vec![self.cluster.self_id()],
                replica_count: 1,
                notes: None,
                backend: StorageBackend::Zfs,
            };
            let record = self.volumes.put_record(record)?;
            self.cluster.bump()?;
            self.replicate().await;
            return Ok(record);
        }
        self.require_storage_bytes(allocated_bytes(&source.path), "clone volume")?;
        let volumes = Arc::clone(&self.volumes);
        let req = req.clone();
        let mut record = tokio::task::spawn_blocking(move || volumes.clone_volume(id, req))
            .await
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::Other, err.to_string()))??;
        let online = self.cluster.online_ids();
        let configured = record.replica_count.max(1);
        let want = replica_want(online.len(), configured);
        record.replica_count = want;
        record.replicas = cluster::place_replicas(&online, want, Some(self.cluster.self_id()));
        record = self.volumes.put_record(record)?;
        self.ensure_replicas(&record).await;
        self.sync_volume_replicas(&record).await;
        self.cluster.bump()?;
        self.replicate().await;
        Ok(record)
    }

    pub async fn snapshot_volume(
        &self,
        id: VolumeId,
        req: SnapshotRequest,
    ) -> Result<VolumeRecord, DaemonError> {
        self.snapshot_volume_forward(id, req, true).await
    }

    /// Snapshot on this node. Peer calls use this so a forward does not loop.
    pub async fn snapshot_volume_here(
        &self,
        id: VolumeId,
        req: SnapshotRequest,
    ) -> Result<VolumeRecord, DaemonError> {
        self.snapshot_volume_forward(id, req, false).await
    }

    async fn snapshot_volume_forward(
        &self,
        id: VolumeId,
        req: SnapshotRequest,
        allow_forward: bool,
    ) -> Result<VolumeRecord, DaemonError> {
        let running = self.running_volume_users(id)?;
        if running.is_empty() {
            let record = self.volumes.snapshot(id, req)?;
            self.sync_volume_replicas(&record).await;
            self.cluster.bump()?;
            self.replicate().await;
            return Ok(record);
        }
        if running.len() > 1 {
            return Err(StorageError::Message(
                "volume is attached to more than one running guest".into(),
            )
            .into());
        }
        let vm = self.store.get(running[0])?;
        let owner = vm.node_id.unwrap_or_else(|| self.cluster.self_id());
        if owner != self.cluster.self_id() {
            if !allow_forward {
                return Err(
                    StorageError::Message("guest is not running on this node".into()).into(),
                );
            }
            let path = format!("/v1/peer/volumes/{id}/snapshot");
            return self.peer_json(owner, &path, &req).await;
        }
        let vol = self.volumes.get_volume(id)?;
        let name = req.name.trim().to_string();
        let notes = req.notes;
        if name.is_empty() {
            return Err(StorageError::Message("snapshot name is required".into()).into());
        }
        if vol.snapshots.iter().any(|snap| snap.name == name) {
            return Err(StorageError::SnapshotExists(name).into());
        }
        let device = pertisk_vmm::disk_device_id(&vm.spec, id);
        match running_snapshot_plan(vol.backend, vol.format, self.vmm.kind(), device) {
            RunningSnapshot::Storage => {
                let record = self.volumes.snapshot(id, SnapshotRequest { name, notes })?;
                self.cluster.bump()?;
                self.replicate().await;
                Ok(record)
            }
            RunningSnapshot::Qemu { device } => {
                self.vmm.snapshot_internal(&vm, &device, &name).await?;
                let record = self.volumes.note_snapshot(id, &name, notes)?;
                self.cluster.bump()?;
                self.replicate().await;
                Ok(record)
            }
            RunningSnapshot::Refuse(msg) => Err(StorageError::Message(msg.into()).into()),
        }
    }

    pub async fn restore_volume(
        &self,
        id: VolumeId,
        name: &str,
    ) -> Result<VolumeRecord, DaemonError> {
        self.require_volume_idle(id, "restore")?;
        let record = self.volumes.restore_snapshot(id, name)?;
        self.sync_volume_replicas(&record).await;
        self.cluster.bump()?;
        self.replicate().await;
        Ok(record)
    }

    pub fn list_isos(&self) -> Result<Vec<IsoRecord>, DaemonError> {
        Ok(self.volumes.list_isos()?)
    }

    pub fn import_iso(&self, req: ImportIsoRequest) -> Result<IsoRecord, DaemonError> {
        Ok(self.volumes.import_iso(&req.path, req.name, req.notes)?)
    }

    pub fn create_cloudinit_iso(&self, req: CloudInitIsoRequest) -> Result<IsoRecord, DaemonError> {
        crate::guest_ssh::ensure_identity();
        Ok(self.volumes.create_cloudinit_iso(req)?)
    }

    pub fn update_iso(&self, name: &str, req: UpdateIsoRequest) -> Result<IsoRecord, DaemonError> {
        let record = if let Some(notes) = req.notes {
            self.volumes.set_iso_notes(name, Some(notes))?
        } else {
            self.volumes.get_iso(name)?
        };
        Ok(record)
    }

    pub fn delete_iso(&self, name: &str) -> Result<(), DaemonError> {
        if !self.iso_users(name)?.is_empty() {
            return Err(DaemonError::IsoBusy(name.to_string()));
        }
        Ok(self.volumes.delete_iso(name)?)
    }

    pub fn attach_disk(
        &self,
        vm_id: VmId,
        req: AttachDiskRequest,
    ) -> Result<VmRecord, DaemonError> {
        let mut vm = self.store.get(vm_id)?;
        self.require_stopped(&vm, "attach disk")?;
        if vm
            .spec
            .disks
            .iter()
            .any(|disk| disk.volume_id == Some(req.volume_id))
        {
            return Ok(vm);
        }
        if !self.volume_users(req.volume_id)?.is_empty() {
            return Err(DaemonError::VolumeBusy(req.volume_id));
        }
        let volume = self.volumes.get_volume(req.volume_id)?;
        let path = if volume.backend.external() {
            volume.path.clone()
        } else {
            self.volumes.local_path(volume.id, volume.format)
        };
        vm.spec.disks.push(DiskSpec {
            path,
            readonly: false,
            cdrom: false,
            volume_id: Some(volume.id),
            iso_name: None,
        });
        self.store.upsert(vm.clone())?;
        Ok(vm)
    }

    pub fn attach_iso(&self, vm_id: VmId, req: AttachIsoRequest) -> Result<VmRecord, DaemonError> {
        let mut vm = self.store.get(vm_id)?;
        self.require_stopped(&vm, "attach iso")?;
        if vm
            .spec
            .disks
            .iter()
            .any(|disk| disk.iso_name.as_deref() == Some(req.iso.as_str()))
        {
            return Ok(vm);
        }
        let iso = self.volumes.get_iso(&req.iso)?;
        vm.spec.disks.push(DiskSpec {
            path: iso.path,
            readonly: true,
            cdrom: true,
            volume_id: None,
            iso_name: Some(iso.name),
        });
        self.store.upsert(vm.clone())?;
        Ok(vm)
    }

    pub fn detach_disk(&self, vm_id: VmId, volume_id: VolumeId) -> Result<VmRecord, DaemonError> {
        let mut vm = self.store.get(vm_id)?;
        self.require_stopped(&vm, "detach disk")?;
        vm.spec
            .disks
            .retain(|disk| disk.volume_id != Some(volume_id));
        self.store.upsert(vm.clone())?;
        Ok(vm)
    }

    pub fn detach_iso(&self, vm_id: VmId, name: &str) -> Result<VmRecord, DaemonError> {
        let mut vm = self.store.get(vm_id)?;
        self.require_stopped(&vm, "detach iso")?;
        vm.spec
            .disks
            .retain(|disk| disk.iso_name.as_deref() != Some(name));
        self.store.upsert(vm.clone())?;
        Ok(vm)
    }

    fn require_stopped(&self, vm: &VmRecord, op: &'static str) -> Result<(), DaemonError> {
        if vm.state == VmState::Running {
            return Err(DaemonError::MustBeStopped(vm.id, op));
        }
        Ok(())
    }

    fn require_not_template(&self, vm: &VmRecord, op: &'static str) -> Result<(), DaemonError> {
        if vm.template {
            return Err(DaemonError::IsTemplate(vm.id, op));
        }
        Ok(())
    }

    pub(crate) fn unique_volume_name(&self, base: &str) -> Result<String, DaemonError> {
        let vols = self.volumes.list_volumes()?;
        if !vols.iter().any(|vol| vol.name == base) {
            return Ok(base.to_string());
        }
        for i in 2..10_000 {
            let name = format!("{base}-{i}");
            if !vols.iter().any(|vol| vol.name == name) {
                return Ok(name);
            }
        }
        Ok(format!("{base}-{}", VolumeId::new()))
    }

    pub(crate) fn require_vm_name_free(&self, name: &str) -> Result<(), DaemonError> {
        if self.store.name_taken(name, None)? {
            return Err(DaemonError::NameTaken(name.to_string()));
        }
        Ok(())
    }

    pub(crate) fn require_storage_bytes(&self, need: u64, what: &str) -> Result<(), DaemonError> {
        const HEADROOM_MIB: u64 = 1024;
        let avail_mib =
            free_space_mib(&self.config.storage.root).or_else(|| free_space_mib(Path::new("/")));
        let Some(avail_mib) = avail_mib else {
            return Ok(());
        };
        let need_mib = need.div_ceil(1024 * 1024).saturating_add(HEADROOM_MIB);
        if avail_mib < need_mib {
            return Err(DaemonError::Capacity(format!(
                "{what} needs {need_mib} MiB free (including {HEADROOM_MIB} MiB headroom); this node has {avail_mib} MiB"
            )));
        }
        Ok(())
    }

    fn iso_users(&self, name: &str) -> Result<Vec<VmId>, DaemonError> {
        Ok(self
            .store
            .list()?
            .into_iter()
            .filter(|vm| {
                vm.spec
                    .disks
                    .iter()
                    .any(|disk| disk.iso_name.as_deref() == Some(name))
            })
            .map(|vm| vm.id)
            .collect())
    }

    fn running_volume_users(&self, id: VolumeId) -> Result<Vec<VmId>, DaemonError> {
        let mut running = Vec::new();
        for vm_id in self.volume_users(id)? {
            let vm = self.store.get(vm_id)?;
            if vm.state == VmState::Running {
                running.push(vm.id);
            }
        }
        Ok(running)
    }

    fn require_volume_idle(&self, id: VolumeId, _op: &str) -> Result<(), DaemonError> {
        for vm_id in self.volume_users(id)? {
            let vm = self.store.get(vm_id)?;
            if vm.state == VmState::Running {
                return Err(DaemonError::MustBeStopped(vm.id, "change disk"));
            }
        }
        Ok(())
    }

    fn volume_users(&self, id: VolumeId) -> Result<Vec<VmId>, DaemonError> {
        Ok(self
            .store
            .list()?
            .into_iter()
            .filter(|vm| vm.spec.disks.iter().any(|disk| disk.volume_id == Some(id)))
            .map(|vm| vm.id)
            .collect())
    }

    /// Diskless guests can move. A guest with disks can move only when every disk is Ceph RBD.
    fn guest_can_ha_restart(&self, vm: &VmRecord) -> bool {
        disks_are_ha_durable(&vm.spec.disks, |id| {
            self.volumes.get_volume(id).ok().map(|vol| vol.backend)
        })
    }

    fn volume_is_backing(&self, id: VolumeId) -> Result<bool, DaemonError> {
        Ok(self
            .volumes
            .list_volumes()?
            .iter()
            .any(|vol| vol.backing_id == Some(id)))
    }

    pub fn list_networks(&self) -> Result<Vec<NetworkRecord>, DaemonError> {
        Ok(self.networks.list()?)
    }

    fn default_clone_network_id(&self) -> Option<NetworkId> {
        let nets = self.networks.list().ok()?;
        nets.iter()
            .find(|n| n.mode == NetworkMode::Nat)
            .or_else(|| nets.first())
            .map(|n| n.id)
    }

    pub fn get_network(&self, id: NetworkId) -> Result<NetworkRecord, DaemonError> {
        Ok(self.networks.get(id)?)
    }

    pub fn create_network(&self, req: CreateNetworkRequest) -> Result<NetworkRecord, DaemonError> {
        Ok(self.networks.create(req)?)
    }

    pub fn rename_network(
        &self,
        id: NetworkId,
        req: RenameNetworkRequest,
    ) -> Result<NetworkRecord, DaemonError> {
        Ok(self.networks.rename(id, req)?)
    }

    pub fn update_network(
        &self,
        id: NetworkId,
        req: UpdateNetworkRequest,
    ) -> Result<NetworkRecord, DaemonError> {
        Ok(self.networks.set_notes(id, req)?)
    }

    pub fn delete_network(&self, id: NetworkId) -> Result<(), DaemonError> {
        if !self.network_users(id)?.is_empty() {
            return Err(DaemonError::NetworkBusy(id));
        }
        Ok(self.networks.delete(id)?)
    }

    pub fn attach_nic(&self, vm_id: VmId, req: AttachNicRequest) -> Result<VmRecord, DaemonError> {
        let mut vm = self.store.get(vm_id)?;
        self.require_stopped(&vm, "attach nic")?;
        let guests = self.store.list()?;
        let used_ips: Vec<String> = guests
            .iter()
            .flat_map(|guest| guest.spec.nets.iter())
            .filter_map(|nic| nic.ip.clone())
            .collect();
        let used_macs: Vec<String> = guests
            .iter()
            .filter(|guest| guest.id != vm_id)
            .flat_map(|guest| guest.spec.nets.iter())
            .filter_map(|nic| nic.mac.clone())
            .collect();
        let nic_index = u8::try_from(vm.spec.nets.len()).unwrap_or(0);
        let mut nic = self.networks.allocate_nic(
            req.network_id,
            vm.id,
            nic_index,
            req.ip.as_deref(),
            &used_ips,
            &used_macs,
            &self.cluster.self_id().as_bytes(),
        )?;
        nic.dual_stack = req.dual_stack;
        vm.spec.nets.push(nic);
        self.store.upsert(vm.clone())?;
        Ok(vm)
    }

    pub fn detach_nic(&self, vm_id: VmId, tap: &str) -> Result<VmRecord, DaemonError> {
        let mut vm = self.store.get(vm_id)?;
        self.require_stopped(&vm, "detach nic")?;
        if let Some(nic) = vm
            .spec
            .nets
            .iter()
            .find(|nic| nic.tap.as_deref() == Some(tap))
            .cloned()
        {
            let _ = self.networks.release_nic(&nic);
        }
        vm.spec.nets.retain(|nic| nic.tap.as_deref() != Some(tap));
        self.store.upsert(vm.clone())?;
        Ok(vm)
    }

    pub fn console_info(&self, id: VmId) -> Result<ConsoleInfo, DaemonError> {
        let vm = self.store.get(id)?;
        let path = vm.serial_log.clone().or(vm.spec.serial_log.clone());
        let size = path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .unwrap_or(0);
        Ok(ConsoleInfo {
            console_type: vm.spec.console_type,
            serial_log: path,
            graphics_socket: vm.graphics_socket.clone(),
            size,
            websocket: format!("/v1/vms/{id}/console/ws"),
            graphics_websocket: vm
                .graphics_socket
                .as_ref()
                .map(|_| format!("/v1/vms/{id}/graphics/ws")),
        })
    }

    /// Resolve SSH user + address for the browser guest SSH tab.
    pub fn guest_ssh_target(
        &self,
        id: VmId,
        user: Option<&str>,
    ) -> Result<crate::guest_ssh::GuestSshTarget, DaemonError> {
        let vm = self.store.get(id)?;
        self.require_not_template(&vm, "ssh")?;
        if vm.state != VmState::Running {
            return Err(DaemonError::Peer(format!(
                "guest {id} is not running (state {})",
                vm.state
            )));
        }
        for nic in &vm.spec.nets {
            if let Some(tap) = nic.tap.as_deref() {
                pertisk_net::disable_tap_offload(tap);
            }
            if let Some(ip) = nic.ip.as_deref() {
                pertisk_net::probe_ipv4(ip);
            }
        }
        let host = vm
            .spec
            .nets
            .iter()
            .find_map(|nic| {
                nic.mac
                    .as_deref()
                    .and_then(pertisk_net::ipv4_for_mac)
                    .or_else(|| {
                        nic.ip
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|s| s.to_string())
                    })
                    .or_else(|| {
                        nic.ipv6
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| {
                                !s.is_empty() && !s.to_ascii_lowercase().starts_with("fe80:")
                            })
                            .map(|s| s.to_string())
                    })
            })
            .ok_or_else(|| {
                DaemonError::Peer(format!(
                    "guest {id} has no IP yet — wait for DHCP/cloud-init or set a static address"
                ))
            })?;
        let mut hints = vec![vm.spec.name.clone()];
        for disk in &vm.spec.disks {
            if let Some(vid) = disk.volume_id {
                if let Ok(vol) = self.volumes.get_volume(vid) {
                    hints.push(vol.name);
                }
            }
            if let Some(iso) = &disk.iso_name {
                hints.push(iso.clone());
            }
        }
        let user = user
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .or_else(|| {
                vm.spec
                    .ssh_user
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
            })
            .unwrap_or_else(|| default_cloud_user(hints.iter().map(|s| s.as_str())).to_string());
        crate::guest_ssh::ensure_identity();
        if let Some(key) = crate::guest_ssh::public_key() {
            let qga = self.config.vmm.run_dir.join(format!("{id}.qga.sock"));
            if let Err(err) =
                pertisk_vmm::qga_ssh_add_authorized_keys(&qga, &user, std::slice::from_ref(&key))
            {
                tracing::debug!(vm = %id, user = %user, error = %err, "qga ssh key inject skipped");
            }
        }
        if vm
            .spec
            .ssh_user
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
        {
            let _ = self.store.update(id, |rec| {
                rec.spec.ssh_user = Some(user.clone());
            });
        }
        Ok(crate::guest_ssh::GuestSshTarget {
            host,
            user,
            identity: crate::guest_ssh::find_identity(),
        })
    }

    pub async fn write_console(&self, id: VmId, text: &str) -> Result<(), DaemonError> {
        let vm = self.store.get(id)?;
        self.attach_console(&vm).await;
        let _ = self.console.write(id, text.as_bytes().to_vec()).await;
        Ok(())
    }

    pub async fn attach_console(&self, vm: &VmRecord) {
        let path = vm
            .serial_log
            .clone()
            .or_else(|| vm.spec.serial_log.clone())
            .unwrap_or_else(|| self.config.vmm.run_dir.join(format!("{}.serial", vm.id)));
        self.console
            .ensure(vm.id, path, vm.console_socket.clone())
            .await;
    }

    pub async fn subscribe_console(
        &self,
        id: VmId,
    ) -> Result<
        (
            tokio::sync::broadcast::Receiver<Vec<u8>>,
            tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
        ),
        DaemonError,
    > {
        let vm = self.store.get(id)?;
        self.attach_console(&vm).await;
        self.console
            .subscribe(id)
            .await
            .ok_or_else(|| DaemonError::Peer(format!("console not ready for {id}")))
    }

    pub fn console_serial(
        &self,
        id: VmId,
        from: u64,
        max: u64,
    ) -> Result<SerialChunk, DaemonError> {
        let info = self.console_info(id)?;
        let Some(path) = info.serial_log else {
            return Ok(SerialChunk {
                from,
                next: from,
                text: String::new(),
            });
        };
        let bytes = std::fs::read(&path).unwrap_or_default();
        let start = usize::try_from(from).unwrap_or(0).min(bytes.len());
        let end = start.saturating_add(usize::try_from(max).unwrap_or(8192).min(64 * 1024));
        let end = end.min(bytes.len());
        let text = String::from_utf8_lossy(&bytes[start..end]).into_owned();
        Ok(SerialChunk {
            from,
            next: from + (end - start) as u64,
            text,
        })
    }

    fn iso_linux_boot_spec(&self, spec: &VmSpec) -> Result<VmSpec, DaemonError> {
        let mut spec = spec.clone();
        if spec.kernel.is_some() {
            return Ok(spec);
        }
        match self.driver() {
            DriverKind::CloudHypervisor | DriverKind::Qemu => {}
            DriverKind::Mock => return Ok(spec),
        }

        // Rocky/Alma/RHEL GenericCloud images ship Secure Boot shim as BOOTX64.EFI.
        // Cloud Hypervisor firmware cannot load it — kernel-boot from the BLS /boot FS.
        if matches!(self.driver(), DriverKind::CloudHypervisor) {
            if let Some(os_disk) = spec.disks.iter().find(|disk| !disk.cdrom) {
                let dest = self.config.storage.root.join("disk-boot").join(
                    os_disk
                        .volume_id
                        .map(|id| id.to_string())
                        .unwrap_or_else(|| {
                            os_disk
                                .path
                                .file_stem()
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_else(|| "disk".into())
                        }),
                );
                if let Some(boot) = pertisk_storage::prepare_shim_disk_boot(&os_disk.path, &dest)? {
                    tracing::info!(
                        disk = %os_disk.path.display(),
                        kernel = %boot.kernel.display(),
                        initramfs = %boot.initramfs.display(),
                        cmdline = %boot.cmdline,
                        "kernel-booting cloud disk (bypassing UEFI shim)"
                    );
                    spec.kernel = Some(boot.kernel);
                    spec.initramfs = Some(boot.initramfs);
                    spec.cmdline = Some(boot.cmdline);
                    return Ok(spec);
                }
            }
        }

        let Some(disk) = spec
            .disks
            .iter()
            .find(|disk| disk.cdrom && !iso_is_cidata(disk))
        else {
            return Ok(spec);
        };
        let metal_iso = iso_is_metal(disk);
        // Installed disks boot via firmware — except Talos/metal ISOs, whose UKI is ~100MiB
        // and OVMF drops to the EFI shell instead of loading it.
        if !metal_iso
            && spec
                .disks
                .iter()
                .any(|disk| !disk.cdrom && pertisk_types::disk_likely_bootable(&disk.path))
        {
            return Ok(spec);
        }
        let name = disk
            .iso_name
            .as_deref()
            .map(std::path::Path::new)
            .and_then(|p| p.file_stem())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "iso".into());
        let dest = self.config.storage.root.join("iso-boot").join(&name);
        if let Some(boot) = pertisk_storage::prepare_linux_iso_boot(&disk.path, &dest)? {
            let initrd_mib = std::fs::metadata(&boot.initramfs)
                .map(|meta| meta.len() / (1024 * 1024))
                .unwrap_or(0) as u32;
            // The guest must hold the compressed initramfs plus its unpacked tmpfs copy; too
            // little RAM makes the kernel skip it and panic with "Unable to mount root fs".
            let talos = boot.cmdline.contains("talos.platform=");
            let needed = if talos {
                2048
            } else {
                (initrd_mib * 8).max(1024)
            };
            if spec.memory_mib < needed {
                return Err(pertisk_types::TypesError::InvalidSpec(format!(
                    "{name} boots a {initrd_mib} MiB initramfs and needs at least {needed} MiB of \
                     guest memory (VM has {}); Linux installers realistically want 2048+ MiB",
                    spec.memory_mib
                ))
                .into());
            }
            tracing::info!(
                iso = %name,
                kernel = %boot.kernel.display(),
                initramfs = %boot.initramfs.display(),
                initrd_mib,
                cmdline = %boot.cmdline,
                "kernel-booting installer ISO (bypassing UEFI shim)"
            );
            spec.kernel = Some(boot.kernel);
            spec.initramfs = Some(boot.initramfs);
            if spec.cmdline.is_none() {
                spec.cmdline = Some(boot.cmdline);
            }
        } else if metal_iso {
            return Err(pertisk_types::TypesError::InvalidSpec(format!(
                "{name} is a Talos/metal ISO but no /boot/vmlinuz was found to kernel-boot; \
                 OVMF cannot load the ~100MiB UKI and drops to the EFI shell"
            ))
            .into());
        }
        Ok(spec)
    }

    /// Drop installer ISOs from the boot config once the VM disk looks installed.
    fn prefer_disk_boot_spec(&self, spec: &VmSpec) -> VmSpec {
        let mut spec = spec.clone();
        let installed = spec
            .disks
            .iter()
            .any(|disk| !disk.cdrom && pertisk_types::disk_likely_bootable(&disk.path));
        if !installed {
            return spec;
        }
        let before = spec.disks.len();
        spec.disks.retain(|disk| {
            if !disk.cdrom || iso_is_cidata(disk) {
                return true;
            }
            // Talos metal ISO must stay attached so we can kernel-boot it; OVMF cannot load the UKI.
            iso_is_metal(disk)
        });
        if spec.disks.len() < before {
            tracing::info!(
                vm = %spec.name,
                "booting from disk; installer ISO omitted (detach ISO in Hardware to remove permanently)"
            );
        }
        spec
    }

    fn prefer_disk_recreate(&self, record: &VmRecord) -> bool {
        let has_installer = record
            .spec
            .disks
            .iter()
            .any(|disk| disk.cdrom && !iso_is_cidata(disk));
        let bootable = record
            .spec
            .disks
            .iter()
            .any(|disk| !disk.cdrom && pertisk_types::disk_likely_bootable(&disk.path));
        has_installer && bootable
    }

    /// Refuse to start when host disk or free RAM is too low (avoids ENOSPC / OOM mid-boot).
    fn ensure_start_capacity(&self, record: &VmRecord) -> Result<(), DaemonError> {
        const MIN_DISK_MIB: u64 = 1024;
        const DISK_HEADROOM_MIB: u64 = 2048;
        let storage_root = &self.config.storage.root;
        let avail_mib = free_space_mib(storage_root).or_else(|| free_space_mib(Path::new("/")));
        if let Some(avail) = avail_mib {
            if avail < MIN_DISK_MIB {
                return Err(DaemonError::Capacity(format!(
                    "only {avail} MiB free on storage (need ≥ {MIN_DISK_MIB} MiB); free disk or expand the appliance volume"
                )));
            }
            if avail < DISK_HEADROOM_MIB {
                tracing::warn!(
                    vm = %record.id,
                    avail_mib = avail,
                    "low disk space before guest start"
                );
            }
        }

        let need = u64::from(record.spec.memory_mib);
        let running_mem: u64 = self
            .store
            .list()
            .unwrap_or_default()
            .into_iter()
            .filter(|vm| {
                vm.id != record.id
                    && vm.state == VmState::Running
                    && vm.node_id == Some(self.cluster.self_id())
            })
            .map(|vm| u64::from(vm.spec.memory_mib))
            .sum();
        if let Some(host_mib) = host_memory_mib() {
            let host_u32 = u32::try_from(host_mib.min(u64::from(u32::MAX))).unwrap_or(u32::MAX);
            let reserve = u64::from(cluster::host_memory_reserve_mib(host_u32));
            let free_for_guests = host_mib.saturating_sub(reserve);
            if !cluster::guest_start_fits(host_mib, running_mem, need) {
                return Err(DaemonError::Capacity(format!(
                    "guest needs {need} MiB; already running {running_mem} MiB of guests on a {host_mib} MiB host ({free_for_guests} MiB available after {reserve} MiB host reserve)"
                )));
            }
        }
        Ok(())
    }

    fn network_users(&self, id: NetworkId) -> Result<Vec<VmId>, DaemonError> {
        Ok(self
            .store
            .list()?
            .into_iter()
            .filter(|vm| vm.spec.nets.iter().any(|nic| nic.network_id == Some(id)))
            .map(|vm| vm.id)
            .collect())
    }

    fn require_quorum(&self) -> Result<(), DaemonError> {
        if !self.cluster.has_quorum() {
            return Err(DaemonError::NoQuorum);
        }
        if self.cluster.is_fenced() {
            return Err(DaemonError::Fenced);
        }
        Ok(())
    }

    fn loads(&self) -> Result<Vec<NodeLoad>, DaemonError> {
        let vms = self.store.list()?;
        let status = self.cluster.status(&[]);
        Ok(status
            .members
            .iter()
            .map(|m| {
                let placed: Vec<_> = vms
                    .iter()
                    .filter(|vm| vm.node_id == Some(m.id) && vm.state == VmState::Running)
                    .collect();
                NodeLoad {
                    id: m.id,
                    online: m.online,
                    cpus: m.cpus,
                    memory_mib: m.memory_mib,
                    used_vcpus: placed.iter().map(|vm| u32::from(vm.spec.vcpus)).sum(),
                    used_memory_mib: placed.iter().map(|vm| vm.spec.memory_mib).sum(),
                }
            })
            .collect())
    }

    fn start_memory_budget_mib(&self) -> Option<u32> {
        let host = host_memory_mib()?;
        let host_u32 = u32::try_from(host.min(u64::from(u32::MAX))).unwrap_or(u32::MAX);
        let self_id = self.cluster.self_id();
        let running: u32 = self
            .store
            .list()
            .unwrap_or_default()
            .into_iter()
            .filter(|vm| vm.state == VmState::Running && vm.node_id == Some(self_id))
            .map(|vm| vm.spec.memory_mib)
            .sum();
        Some(cluster::guest_memory_budget_mib(host_u32).saturating_sub(running))
    }

    pub fn upload_tmp_path(&self, prefix: &str, ext: &str) -> Result<PathBuf, DaemonError> {
        let dir = self.config.storage.root.join("tmp");
        std::fs::create_dir_all(&dir)?;
        Ok(dir.join(format!("{prefix}-{}.{ext}", uuid::Uuid::new_v4())))
    }

    fn pick_node(
        &self,
        spec: &VmSpec,
        prefer: Option<pertisk_types::NodeId>,
        except: Option<VmId>,
    ) -> Result<pertisk_types::NodeId, DaemonError> {
        self.cluster.touch_self();
        let loads = self.loads()?;
        let affinity = self.volume_affinity(spec);
        cluster::schedule_spread(
            &loads,
            spec,
            prefer,
            &affinity,
            &self.group_nodes(spec, except),
        )
        .ok_or_else(|| DaemonError::Unschedulable(self.unschedulable_detail(&loads)))
    }

    /// Honor an explicit migrate target when it fits. Group spread does not override it.
    fn pick_node_pinned(
        &self,
        spec: &VmSpec,
        prefer: Option<pertisk_types::NodeId>,
    ) -> Result<pertisk_types::NodeId, DaemonError> {
        self.cluster.touch_self();
        let loads = self.loads()?;
        let affinity = self.volume_affinity(spec);
        cluster::schedule_storage(&loads, spec, prefer, &affinity)
            .ok_or_else(|| DaemonError::Unschedulable(self.unschedulable_detail(&loads)))
    }

    fn pick_node_excluding(
        &self,
        spec: &VmSpec,
        exclude: pertisk_types::NodeId,
        except: Option<VmId>,
    ) -> Result<pertisk_types::NodeId, DaemonError> {
        self.cluster.touch_self();
        let loads: Vec<_> = self
            .loads()?
            .into_iter()
            .filter(|n| n.id != exclude)
            .collect();
        let affinity = self.volume_affinity(spec);
        cluster::schedule_spread(
            &loads,
            spec,
            None,
            &affinity,
            &self.group_nodes(spec, except),
        )
        .ok_or_else(|| DaemonError::Unschedulable(self.unschedulable_detail(&loads)))
    }

    /// Place a defined guest (create / template import). RAM is checked on start.
    fn pick_node_define(
        &self,
        spec: &VmSpec,
        prefer: Option<pertisk_types::NodeId>,
    ) -> Result<pertisk_types::NodeId, DaemonError> {
        self.cluster.touch_self();
        let loads = self.loads()?;
        let affinity = self.volume_affinity(spec);
        cluster::schedule_define_spread(&loads, prefer, &affinity, &self.group_nodes(spec, None))
            .ok_or_else(|| DaemonError::Unschedulable(self.unschedulable_detail(&loads)))
    }

    fn unschedulable_detail(&self, loads: &[NodeLoad]) -> String {
        if loads.is_empty() {
            return "no members".into();
        }
        loads
            .iter()
            .map(|n| {
                format!(
                    "{} online={} vcpu {}/{} mem {}/{} MiB guest ({} MiB host)",
                    n.id,
                    n.online,
                    n.used_vcpus,
                    n.cpus,
                    n.used_memory_mib,
                    cluster::guest_memory_budget_mib(n.memory_mib),
                    n.memory_mib
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Nodes that already hold another guest in this placement group.
    fn group_nodes(&self, spec: &VmSpec, except: Option<VmId>) -> Vec<pertisk_types::NodeId> {
        let Some(group) = placement_group(spec.group.as_deref()) else {
            return Vec::new();
        };
        self.store
            .list()
            .unwrap_or_default()
            .into_iter()
            .filter(|vm| {
                !vm.template
                    && Some(vm.id) != except
                    && placement_group(vm.spec.group.as_deref()).as_deref() == Some(group.as_str())
            })
            .filter_map(|vm| vm.node_id)
            .collect()
    }

    fn volume_affinity(&self, spec: &VmSpec) -> Vec<pertisk_types::NodeId> {
        let mut sets = Vec::new();
        for disk in &spec.disks {
            let Some(id) = disk.volume_id else {
                continue;
            };
            let Ok(vol) = self.volumes.get_volume(id) else {
                continue;
            };
            if vol.backend == StorageBackend::Rbd || vol.replicas.is_empty() {
                continue;
            }
            sets.push(vol.replicas);
        }
        if sets.is_empty() {
            return Vec::new();
        }
        let mut acc = sets.remove(0);
        for set in sets {
            acc.retain(|id| set.contains(id));
        }
        acc
    }

    fn localize_disks(&self, record: &mut VmRecord) -> Result<(), DaemonError> {
        for disk in &mut record.spec.disks {
            if let Some(id) = disk.volume_id {
                let Ok(vol) = self.volumes.get_volume(id) else {
                    continue;
                };
                if vol.backend.external() {
                    disk.path = vol.path;
                    continue;
                }
                disk.path = self.volumes.local_path(vol.id, vol.format);
                continue;
            }
            // ISO paths are node-local absolute paths; remap by inventory name.
            if let Some(name) = disk.iso_name.as_deref()
                && let Ok(iso) = self.volumes.get_iso(name)
            {
                disk.path = iso.path;
            }
        }
        Ok(())
    }

    pub fn snapshot(&self) -> Result<pertisk_types::ClusterSnapshot, DaemonError> {
        let mut snap = self.cluster.membership_snapshot();
        snap.vms = self.store.list()?;
        snap.volumes = self.volumes.list_volumes()?;
        Ok(snap)
    }

    pub fn apply_snapshot(&self, snap: pertisk_types::ClusterSnapshot) -> Result<(), DaemonError> {
        if snap.generation < self.cluster.generation() {
            return Ok(());
        }
        // Equal generation: refresh membership only. Replacing VMs/volumes here
        // makes split-brain last-writer-wins and can stop guests mid-start.
        let replace_inventory = snap.generation > self.cluster.generation();
        self.cluster.apply_membership(&snap)?;
        if replace_inventory {
            self.store.replace_all(snap.vms)?;
            self.volumes.replace_records(snap.volumes)?;
        }
        Ok(())
    }

    /// Adopt a join-accept snapshot even when our local generation is higher.
    pub fn apply_join_snapshot(
        &self,
        snap: pertisk_types::ClusterSnapshot,
    ) -> Result<(), DaemonError> {
        let secret = snap.secret.clone();
        let generation = snap.generation;
        self.cluster.apply_membership_forced(&snap)?;
        self.store.replace_all(snap.vms)?;
        self.volumes.replace_records(snap.volumes)?;
        if self.cluster.secret() != secret || self.cluster.generation() != generation {
            return Err(DaemonError::Peer(
                "join failed: could not adopt peer cluster state (leave and retry)".into(),
            ));
        }
        Ok(())
    }

    pub fn apply_accept(
        &self,
        node: pertisk_types::NodeRecord,
    ) -> Result<pertisk_types::ClusterSnapshot, DaemonError> {
        self.require_quorum()?;
        self.cluster.add_member(node)?;
        self.snapshot()
    }

    pub async fn accept_node(
        &self,
        node: pertisk_types::NodeRecord,
    ) -> Result<pertisk_types::ClusterSnapshot, DaemonError> {
        self.require_quorum()?;
        if !self.cluster.is_leader()
            && let Some(leader) = self.cluster.leader_id()
            && leader != self.cluster.self_id()
        {
            let snap: pertisk_types::ClusterSnapshot =
                self.peer_json(leader, "/v1/peer/accept", &node).await?;
            self.apply_snapshot(snap.clone())?;
            return Ok(snap);
        }
        let snap = self.apply_accept(node)?;
        self.replicate().await;
        Ok(snap)
    }

    pub async fn join_cluster(
        &self,
        peer: &str,
        username: &str,
        password: &str,
    ) -> Result<pertisk_types::ClusterStatus, DaemonError> {
        let peer = peer.trim_end_matches('/');
        // Advertise HTTPS before accept so the peer stores a reachable URL for heartbeats.
        let desired = crate::cluster::advertise_peer_url(
            &self.config.daemon.listen,
            self.config.daemon.effective_tls_listen().as_deref(),
            self.config.cluster.peer_url.as_deref(),
        );
        if !crate::cluster::is_loopback_peer_url(&desired) {
            let _ = self.cluster.set_peer_url(desired);
        }
        let login: pertisk_api::TokenResponse = self
            .http
            .post(format!("{peer}/v1/login"))
            .json(&pertisk_api::LoginRequest {
                username: username.into(),
                password: password.into(),
            })
            .send()
            .await
            .map_err(|err| DaemonError::Peer(err.to_string()))?
            .error_for_status()
            .map_err(|err| DaemonError::Peer(err.to_string()))?
            .json()
            .await
            .map_err(|err| DaemonError::Peer(err.to_string()))?;
        let remote: pertisk_types::ClusterStatus = self
            .http
            .get(format!("{peer}/v1/cluster"))
            .header("Authorization", format!("Bearer {}", login.token))
            .send()
            .await
            .map_err(|err| DaemonError::Peer(err.to_string()))?
            .error_for_status()
            .map_err(|err| DaemonError::Peer(err.to_string()))?
            .json()
            .await
            .map_err(|err| DaemonError::Peer(err.to_string()))?;
        let snap: pertisk_types::ClusterSnapshot = self
            .http
            .post(format!("{peer}/v1/cluster/accept"))
            .header("Authorization", format!("Bearer {}", login.token))
            .json(&self.cluster.self_record())
            .send()
            .await
            .map_err(|err| DaemonError::Peer(err.to_string()))?
            .error_for_status()
            .map_err(|err| DaemonError::Peer(err.to_string()))?
            .json()
            .await
            .map_err(|err| DaemonError::Peer(err.to_string()))?;
        self.apply_join_snapshot(snap)?;
        self.cluster
            .set_member_peer_url(remote.self_id, peer.to_string())?;
        // We just authenticated to this peer — treat it as online immediately.
        self.cluster.touch(remote.self_id, None);
        self.cluster.touch(self.cluster.self_id(), None);
        let _ = self.cluster.heal_remote_peer_urls();
        let status = self.cluster_status()?;
        if status.members.len() < 2 {
            return Err(DaemonError::Peer(
                "join failed: peer cluster state was not applied (leave both sides and retry)"
                    .into(),
            ));
        }
        Ok(status)
    }

    pub fn on_heartbeat(
        &self,
        msg: pertisk_types::HeartbeatMessage,
    ) -> Result<Option<pertisk_types::ClusterSnapshot>, DaemonError> {
        let from = msg.from;
        self.cluster.touch(from, Some(msg.member));
        if let Some(snap) = msg.snapshot {
            if snap.generation > self.cluster.generation() {
                self.apply_snapshot(snap)?;
                self.cluster.touch(from, None);
            } else if snap.generation < self.cluster.generation() {
                return Ok(Some(self.snapshot()?));
            }
        }
        if msg.generation < self.cluster.generation() {
            return Ok(Some(self.snapshot()?));
        }
        Ok(None)
    }

    pub async fn cluster_tick(&self) -> Result<(), DaemonError> {
        self.cluster.touch_self();
        let desired = crate::cluster::advertise_peer_url(
            &self.config.daemon.listen,
            self.config.daemon.effective_tls_listen().as_deref(),
            self.config.cluster.peer_url.as_deref(),
        );
        let current = self.cluster.self_record().peer_url;
        if !crate::cluster::is_loopback_peer_url(&desired)
            && (crate::cluster::is_loopback_peer_url(&current)
                || (current.starts_with("http://") && desired.starts_with("https://")))
        {
            let _ = self.cluster.set_peer_url(desired);
        }
        let _ = self.cluster.heal_remote_peer_urls();
        self.check_node_offline_notifications();
        // Apply peer inventory before HA/autostart so a restart does not boot
        // guests the other node already owns (that dual-run then stop/start-loops).
        self.send_heartbeats().await;
        self.refresh_witness().await;
        let quorum = self.cluster.has_quorum();
        let ha_armed = self.cluster.is_ha_armed();
        if ha_armed {
            if self.cluster.set_fenced(!quorum) && !quorum {
                self.fence_local().await;
            }
        } else if quorum {
            let _ = self.cluster.set_fenced(false);
        }
        self.reconcile_local_vms().await;
        if quorum {
            if ha_armed {
                self.recover_ha().await?;
            }
            self.autostart_local().await;
        }
        // Replica rebuild copies disk images and can run for minutes. Never await it
        // on the heartbeat tick — a 2-node cluster loses quorum after a few missed beats.
        if self.cluster.has_quorum() && self.cluster.is_leader() {
            if let Ok(guard) = self.rebuild.clone().try_lock_owned() {
                let svc = self.clone();
                tokio::spawn(async move {
                    let _guard = guard;
                    svc.rebuild_volumes().await;
                });
            }
        }
        if self.cluster.has_quorum() {
            if let Ok(guard) = self.backup_sched.clone().try_lock_owned() {
                let svc = self.clone();
                tokio::spawn(async move {
                    let _guard = guard;
                    svc.run_due_backup_schedules().await;
                });
            }
            if let Ok(guard) = self.snap_sched.clone().try_lock_owned() {
                let svc = self.clone();
                tokio::spawn(async move {
                    let _guard = guard;
                    svc.run_due_snapshot_schedules().await;
                });
            }
        }
        Ok(())
    }

    /// Ask the witness for the 2-node tie. A failed call keeps the previous grant until it expires.
    async fn refresh_witness(&self) {
        let Some(url) = self.config.cluster.witness_url.clone() else {
            return;
        };
        let Some(secret) = self.config.cluster.witness_secret.clone() else {
            return;
        };
        if secret.is_empty() || self.cluster.member_count() != 2 || self.cluster.majority() {
            return;
        }
        let endpoint = format!("{}/v1/witness/claim", url.trim_end_matches('/'));
        let claim = pertisk_types::WitnessClaim {
            node_id: self.cluster.self_id(),
        };
        let Ok(response) = self
            .http
            .post(endpoint)
            .header("x-pertisk-peer", secret)
            .json(&claim)
            .send()
            .await
        else {
            return;
        };
        if !response.status().is_success() {
            return;
        }
        let Ok(grant) = response.json::<pertisk_types::WitnessGrant>().await else {
            return;
        };
        self.cluster.note_witness(grant.holder, grant.ttl_ms);
    }

    /// ACPI shutdown all running guests on this node (used before daemon exit).
    /// Leave store state as Running so the next boot restores them.
    pub async fn shutdown_all_local_vms(&self) {
        let Ok(vms) = self.store.list() else {
            return;
        };
        let self_id = self.cluster.self_id();
        for vm in vms {
            if vm.state != VmState::Running || vm.node_id != Some(self_id) {
                continue;
            }
            tracing::info!(
                vm = %vm.id,
                "stopping guest before node exit; will restore on boot"
            );
            self.console.drop_vm(vm.id).await;
            if let Err(err) = self.vmm.shutdown(&vm).await {
                tracing::warn!(vm = %vm.id, error = %err, "guest shutdown on daemon exit failed");
                let _ = self.vmm.stop(&vm).await;
            }
        }
    }

    fn running_local_guest_count(&self) -> usize {
        let Ok(vms) = self.store.list() else {
            return 0;
        };
        let self_id = self.cluster.self_id();
        vms.iter()
            .filter(|vm| vm.state == VmState::Running && vm.node_id == Some(self_id))
            .count()
    }

    /// ACPI-stop local guests, then schedule hypervisor poweroff/reboot.
    pub fn begin_host_power(
        &self,
        user: &AuthUser,
        action: HostPowerAction,
    ) -> Result<HostPowerResult, DaemonError> {
        let override_cmd = self.config.daemon.host_power_cmd.as_deref();
        if override_cmd.is_none() && !cfg!(target_os = "linux") {
            return Err(DaemonError::HostPower(
                "hypervisor shutdown/reboot is only supported on Linux".into(),
            ));
        }
        let guests = self.running_local_guest_count();
        let kind = match action {
            HostPowerAction::Shutdown => "host.shutdown",
            HostPowerAction::Reboot => "host.reboot",
        };
        let task = self.begin_task(&user.username, kind, Some("host"))?;
        let svc = self.clone();
        let task_id = task.id.clone();
        tokio::spawn(async move {
            tracing::info!(
                action = action.as_str(),
                guests,
                "host power: shutting down local guests"
            );
            svc.shutdown_all_local_vms().await;
            let result = svc.execute_host_power(action).await;
            let mapped = result.map_err(|err| err.to_string());
            if let Err(err) = &mapped {
                tracing::error!(action = action.as_str(), error = %err, "host power failed");
            }
            let _ = svc.finish_task(&task_id, mapped);
        });
        Ok(HostPowerResult {
            ok: true,
            action: action.as_str().into(),
            guests,
        })
    }

    async fn execute_host_power(&self, action: HostPowerAction) -> Result<(), DaemonError> {
        tokio::time::sleep(host_power_delay()).await;
        let Some(argv) = host_power_argv(self.config.daemon.host_power_cmd.as_deref(), action)
        else {
            tracing::info!(action = action.as_str(), "host power skipped");
            return Ok(());
        };
        tracing::info!(command = ?argv, "host power");
        let mut cmd = tokio::process::Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        let status = cmd
            .status()
            .await
            .map_err(|err| DaemonError::HostPower(format!("{}: {err}", argv[0])))?;
        if !status.success() {
            return Err(DaemonError::HostPower(format!(
                "{} exited {status}",
                argv.join(" ")
            )));
        }
        Ok(())
    }

    /// Poll the hypervisor until the guest exits, then mark the VM stopped.
    fn spawn_exit_watch(&self, record: &VmRecord) {
        if record.state != VmState::Running {
            return;
        }
        let self_id = self.cluster.self_id();
        if record.node_id != Some(self_id) {
            return;
        }
        let vmm = self.vmm.clone();
        let service = self.clone();
        let id = record.id;
        let snapshot = record.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                let Ok(current) = service.store.get(id) else {
                    break;
                };
                if current.state != VmState::Running {
                    break;
                }
                if !vmm.is_running(&snapshot).await {
                    if let Err(err) = service.on_guest_exited(id).await {
                        tracing::warn!(vm = %id, error = %err, "guest exit cleanup failed");
                    }
                    break;
                }
            }
        });
    }

    /// Mark a VM stopped after the guest or hypervisor process exits without an API stop.
    async fn on_guest_exited(&self, id: VmId) -> Result<(), DaemonError> {
        let mut record = self.store.get(id)?;
        if record.state != VmState::Running {
            return Ok(());
        }
        if record.node_id != Some(self.cluster.self_id()) {
            return Ok(());
        }
        tracing::info!(vm = %id, "guest exited; marking stopped");
        self.console.drop_vm(id).await;
        let _ = self.vmm.stop(&record).await;
        record.state = VmState::Stopped;
        record.pid = None;
        record.last_error = None;
        self.store.upsert(record.clone())?;
        self.cluster.bump()?;
        self.replicate().await;
        self.sync_vm_volumes(&record).await;
        Ok(())
    }

    /// Correct stale Running state when the hypervisor process is already gone,
    /// and stop guests this node no longer owns (HA / snapshot moved them).
    pub(crate) async fn reconcile_local_vms(&self) {
        let self_id = self.cluster.self_id();
        let Ok(vms) = self.store.list() else {
            return;
        };
        for vm in vms {
            let mine = vm.node_id == Some(self_id);
            let alive = self.vmm.is_running(&vm).await;
            if alive && !mine {
                tracing::warn!(
                    vm = %vm.id,
                    owner = ?vm.node_id,
                    "stopping guest owned by another node"
                );
                let _ = self.apply_drop(&vm).await;
                continue;
            }
            if mine && vm.state == VmState::Running && !alive {
                if !vm.template {
                    self.restore_on_boot
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .insert(vm.id);
                }
                if let Err(err) = self.on_guest_exited(vm.id).await {
                    tracing::warn!(vm = %vm.id, error = %err, "reconcile stop failed");
                }
            }
        }
    }

    async fn fence_local(&self) {
        let self_id = self.cluster.self_id();
        let Ok(vms) = self.store.list() else {
            return;
        };
        for vm in vms {
            if vm.node_id == Some(self_id) && vm.state == VmState::Running {
                let _ = self.vmm.stop(&vm).await;
                let mut stopped = vm;
                stopped.state = VmState::Stopped;
                let _ = self.store.upsert(stopped);
            }
        }
    }

    async fn recover_ha(&self) -> Result<(), DaemonError> {
        if !self.cluster.is_ha_armed() {
            return Ok(());
        }
        let loads = self.loads()?;
        let vms = self.store.list()?;
        for mut vm in vms {
            if vm.template || !vm.spec.ha || vm.state != VmState::Running {
                continue;
            }
            let Some(owner) = vm.node_id else {
                continue;
            };
            let owner_online = loads.iter().any(|n| n.id == owner && n.online);
            if owner_online {
                continue;
            }
            if !self.guest_can_ha_restart(&vm) {
                tracing::warn!(vm = %vm.id, "HA skipped; local disks are not shared");
                vm.state = VmState::Failed;
                vm.last_error = Some(
                    "HA restart needs Ceph RBD disks; local files stay on the lost node".into(),
                );
                let _ = self.store.upsert(vm.clone());
                self.notify_vm("vm.failed", &vm, "HA restart needs Ceph RBD disks");
                self.cluster.bump()?;
                continue;
            }
            let affinity: Vec<_> = self
                .volume_affinity(&vm.spec)
                .into_iter()
                .filter(|id| loads.iter().any(|n| n.id == *id && n.online))
                .collect();
            eprintln!(
                "recovery candidate self={} vm={} owner={} affinity={:?} loads={:?}",
                self.cluster.self_id(),
                vm.id,
                owner,
                affinity,
                loads.iter().map(|n| (n.id, n.online)).collect::<Vec<_>>()
            );
            let Some(dest) = cluster::schedule_spread(
                &loads,
                &vm.spec,
                affinity.first().copied(),
                &affinity,
                &self.group_nodes(&vm.spec, Some(vm.id)),
            ) else {
                continue;
            };
            if dest == owner {
                continue;
            }
            tracing::warn!(vm = %vm.id, from = %owner, to = %dest, "ha restart");
            let mut moving = vm.clone();
            moving.node_id = Some(dest);
            moving.state = VmState::Created;
            let prepared = if dest == self.cluster.self_id() {
                self.pull_missing_volumes(&moving)
                    .await
                    .map(|_| ())
                    .map_err(|err| {
                        DaemonError::Peer(format!("ha pull volumes for {} failed: {err}", vm.id))
                    })
            } else {
                self.ensure_volumes_on_node(&moving, dest).await
            };
            if let Err(err) = prepared {
                tracing::warn!(vm = %vm.id, %err, "ha restart missing replica");
                vm.state = VmState::Failed;
                vm.last_error = Some(err.to_string());
                let _ = self.store.upsert(vm.clone());
                self.notify_vm("vm.failed", &vm, &format!("HA restart failed: {err}"));
                continue;
            }
            match if dest == self.cluster.self_id() {
                self.apply_run(moving).await
            } else {
                self.peer_run(dest, moving).await
            } {
                Ok(started) => {
                    let mut stale = vm.clone();
                    stale.node_id = Some(owner);
                    if owner == self.cluster.self_id() {
                        let _ = self.apply_drop(&stale).await;
                    } else {
                        let _ = self.peer_drop(owner, &stale).await;
                    }
                    let _ = self.store.upsert(started);
                }
                Err(err) => {
                    tracing::warn!(vm = %vm.id, %err, "ha restart failed");
                    vm.state = VmState::Failed;
                    vm.last_error = Some(err.to_string());
                    let _ = self.store.upsert(vm.clone());
                    self.notify_vm("vm.failed", &vm, &format!("HA restart failed: {err}"));
                }
            }
            self.cluster.bump()?;
        }
        self.replicate().await;
        Ok(())
    }

    /// Start local guests with `autostart` once per daemon lifetime, after `autostart_delay`.
    /// Guests created while this process is running are skipped (use Start after create).
    async fn autostart_local(&self) {
        if self.cluster.is_fenced() {
            return;
        }
        let self_id = self.cluster.self_id();
        let elapsed = self.started_at.elapsed().as_secs();
        let Ok(vms) = self.store.list() else {
            return;
        };
        let created: HashSet<VmId> = self
            .created_this_boot
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone();
        let restore: HashSet<VmId> = self
            .restore_on_boot
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone();
        let mut candidates: Vec<_> = vms
            .into_iter()
            .filter(|vm| {
                !vm.template
                    && vm.node_id == Some(self_id)
                    && !created.contains(&vm.id)
                    && (vm.spec.autostart || restore.contains(&vm.id))
            })
            .collect();
        candidates.sort_by_key(|vm| (vm.spec.autostart_order, vm.spec.autostart_delay, vm.id));
        for vm in candidates {
            if elapsed < vm.spec.autostart_delay {
                continue;
            }
            {
                let mut done = self
                    .autostarted
                    .lock()
                    .unwrap_or_else(|err| err.into_inner());
                if !done.insert(vm.id) {
                    continue;
                }
            }
            if vm.state == VmState::Running {
                continue;
            }
            if !matches!(
                vm.state,
                VmState::Created | VmState::Stopped | VmState::Failed
            ) {
                continue;
            }
            tracing::info!(
                vm = %vm.id,
                delay = vm.spec.autostart_delay,
                order = vm.spec.autostart_order,
                "autostart"
            );
            if let Err(err) = self.ensure_start_capacity(&vm) {
                tracing::warn!(vm = %vm.id, error = %err, "autostart skipped (capacity)");
                let mut done = self.autostarted.lock().unwrap_or_else(|e| e.into_inner());
                done.remove(&vm.id);
                break;
            }
            if let Err(err) = self.start_local(vm.id).await {
                tracing::warn!(vm = %vm.id, error = %err, "autostart failed");
            }
            // Stagger heavy boots so qcow2 growth / memory pressure don't pile up.
            // start_local already holds a 20s gate cooldown on real hypervisors.
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
    }

    async fn send_heartbeats(&self) {
        // Always ship inventory so a follower that raced ahead (HA start while
        // the peer looked offline) can push a higher generation to the leader.
        let mut msg = self.cluster.heartbeat_out(true);
        msg.snapshot = Some(
            self.snapshot()
                .unwrap_or_else(|_| self.cluster.membership_snapshot()),
        );
        for (id, url) in self.cluster.peer_urls_except_self() {
            let endpoint = format!("{}/v1/peer/heartbeat", url.trim_end_matches('/'));
            match self
                .http
                .post(&endpoint)
                .timeout(std::time::Duration::from_secs(8))
                .header("x-pertisk-peer", self.cluster.secret())
                .json(&msg)
                .send()
                .await
            {
                Ok(res) if res.status().is_success() => {
                    // A 200 means the peer is alive even if we have not received their
                    // heartbeat (e.g. they were stuck rebuilding volumes).
                    self.cluster.touch(id, None);
                    if let Ok(Some(snap)) =
                        res.json::<Option<pertisk_types::ClusterSnapshot>>().await
                    {
                        let _ = self.apply_snapshot(snap);
                        self.cluster.touch(id, None);
                    }
                }
                Ok(res) => {
                    tracing::warn!(
                        peer = %id,
                        url = %endpoint,
                        status = %res.status(),
                        "cluster heartbeat rejected"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        peer = %id,
                        url = %endpoint,
                        error = %err,
                        "cluster heartbeat failed"
                    );
                }
            }
        }
    }

    async fn replicate(&self) {
        if !self.cluster.is_leader() {
            return;
        }
        let Ok(snap) = self.snapshot() else {
            return;
        };
        for (_id, url) in self.cluster.peer_urls_online_except_self() {
            let url = format!("{}/v1/peer/snapshot", url.trim_end_matches('/'));
            let _ = self
                .http
                .post(&url)
                .header("x-pertisk-peer", self.cluster.secret())
                .json(&snap)
                .send()
                .await;
        }
    }

    async fn peer_run(
        &self,
        dest: pertisk_types::NodeId,
        record: VmRecord,
    ) -> Result<VmRecord, DaemonError> {
        if dest == self.cluster.self_id() {
            return self.apply_run(record).await;
        }
        self.peer_json(dest, "/v1/peer/run", &record).await
    }

    async fn peer_stop(
        &self,
        dest: pertisk_types::NodeId,
        record: VmRecord,
    ) -> Result<VmRecord, DaemonError> {
        self.peer_json(dest, "/v1/peer/stop", &record).await
    }

    async fn peer_shutdown(
        &self,
        dest: pertisk_types::NodeId,
        record: VmRecord,
    ) -> Result<VmRecord, DaemonError> {
        self.peer_json(dest, "/v1/peer/shutdown", &record).await
    }

    async fn peer_restart(
        &self,
        dest: pertisk_types::NodeId,
        record: VmRecord,
    ) -> Result<VmRecord, DaemonError> {
        self.peer_json(dest, "/v1/peer/restart", &record).await
    }

    async fn peer_drop(
        &self,
        dest: pertisk_types::NodeId,
        record: &VmRecord,
    ) -> Result<(), DaemonError> {
        let _: serde_json::Value = self.peer_json(dest, "/v1/peer/drop", record).await?;
        Ok(())
    }

    async fn peer_json_timeout<T: serde::de::DeserializeOwned, B: serde::Serialize>(
        &self,
        dest: pertisk_types::NodeId,
        path: &str,
        body: &B,
        timeout: std::time::Duration,
    ) -> Result<T, DaemonError> {
        let url = self
            .cluster
            .member_url(dest)
            .ok_or_else(|| DaemonError::Peer(format!("unknown node {dest}")))?;
        let response = self
            .http
            .post(format!("{}{path}", url.trim_end_matches('/')))
            .timeout(timeout)
            .header("x-pertisk-peer", self.cluster.secret())
            .json(body)
            .send()
            .await
            .map_err(|err| DaemonError::Peer(err.to_string()))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(DaemonError::Peer(format!("{status}: {text}")));
        }
        serde_json::from_str(&text).map_err(|err| DaemonError::Peer(err.to_string()))
    }

    async fn peer_json<T: serde::de::DeserializeOwned, B: serde::Serialize>(
        &self,
        dest: pertisk_types::NodeId,
        path: &str,
        body: &B,
    ) -> Result<T, DaemonError> {
        let url = self
            .cluster
            .member_url(dest)
            .ok_or_else(|| DaemonError::Peer(format!("unknown node {dest}")))?;
        let response = self
            .http
            .post(format!("{}{path}", url.trim_end_matches('/')))
            .header("x-pertisk-peer", self.cluster.secret())
            .json(body)
            .send()
            .await
            .map_err(|err| DaemonError::Peer(err.to_string()))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(DaemonError::Peer(format!("{status}: {text}")));
        }
        serde_json::from_str(&text).map_err(|err| DaemonError::Peer(err.to_string()))
    }

    pub fn apply_ensure_volume(&self, record: VolumeRecord) -> Result<VolumeRecord, DaemonError> {
        Ok(self.volumes.ensure_local(&record)?)
    }

    pub fn apply_volume_blob(
        &self,
        id: VolumeId,
        bytes: &[u8],
    ) -> Result<VolumeRecord, DaemonError> {
        if self.volumes.get_volume(id).is_err() {
            return Err(DaemonError::Storage(StorageError::NotFound(id)));
        }
        Ok(self.volumes.write_blob(id, bytes)?)
    }

    pub fn apply_volume_blob_path(
        &self,
        id: VolumeId,
        src: &Path,
    ) -> Result<VolumeRecord, DaemonError> {
        if self.volumes.get_volume(id).is_err() {
            return Err(DaemonError::Storage(StorageError::NotFound(id)));
        }
        Ok(self.volumes.write_blob_from_path(id, src)?)
    }

    pub fn volume_stat(&self, id: VolumeId) -> Result<serde_json::Value, DaemonError> {
        let (exists, size) = self.volumes.local_stat(id).unwrap_or((false, 0));
        let allocated = if exists {
            self.volumes.local_allocated(id).unwrap_or(size)
        } else {
            0
        };
        let free_bytes = free_space_mib(&self.config.storage.root)
            .or_else(|| free_space_mib(Path::new("/")))
            .map(|mib| mib.saturating_mul(1024 * 1024));
        Ok(serde_json::json!({
            "exists": exists,
            "size": size,
            "allocated": allocated,
            "free_bytes": free_bytes,
        }))
    }

    pub fn apply_delete_replica(&self, id: VolumeId) -> Result<(), DaemonError> {
        match self.volumes.delete_volume(id) {
            Ok(()) | Err(StorageError::NotFound(_)) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    async fn ensure_replicas(&self, record: &VolumeRecord) {
        let online = self.cluster.online_ids();
        for replica in &record.replicas {
            if *replica == self.cluster.self_id() {
                let _ = self.volumes.ensure_local(record);
                continue;
            }
            if !online.contains(replica) {
                continue;
            }
            let _ = self
                .peer_json::<VolumeRecord, _>(*replica, "/v1/peer/volumes/ensure", record)
                .await;
        }
    }

    /// Copy library ISOs the guest still has attached, so a CD-ROM opens on the destination.
    async fn ensure_isos_on_node(
        &self,
        vm: &VmRecord,
        dest: pertisk_types::NodeId,
    ) -> Result<(), DaemonError> {
        if dest == self.cluster.self_id() {
            return Ok(());
        }
        for disk in &vm.spec.disks {
            if !disk.cdrom {
                continue;
            }
            let Some(name) = disk.iso_name.as_deref() else {
                continue;
            };
            let iso = self.volumes.get_iso(name)?;
            if !iso.path.is_file() {
                return Err(DaemonError::Peer(format!("iso {name} is not a local file")));
            }
            let remote = self.peer_iso_stat(dest, name).await?;
            if remote.0 && remote.1 == iso.size_bytes {
                continue;
            }
            self.peer_put_iso(dest, name, &iso.path, iso.size_bytes)
                .await
                .map_err(|err| DaemonError::Peer(format!("copy iso {name} to {dest}: {err}")))?;
        }
        Ok(())
    }

    async fn peer_iso_stat(
        &self,
        dest: pertisk_types::NodeId,
        name: &str,
    ) -> Result<(bool, u64), DaemonError> {
        let url = self
            .cluster
            .member_url(dest)
            .ok_or_else(|| DaemonError::Peer(format!("unknown node {dest}")))?;
        let response = self
            .http
            .get(format!(
                "{}/v1/peer/isos/{}/stat",
                url.trim_end_matches('/'),
                urlencoding(name)
            ))
            .header("x-pertisk-peer", self.cluster.secret())
            .timeout(std::time::Duration::from_secs(8))
            .send()
            .await
            .map_err(|err| DaemonError::Peer(err.to_string()))?;
        if !response.status().is_success() {
            return Err(DaemonError::Peer(format!("{}", response.status())));
        }
        let value: serde_json::Value = response
            .json()
            .await
            .map_err(|err| DaemonError::Peer(err.to_string()))?;
        Ok((
            value
                .get("exists")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            value.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
        ))
    }

    async fn peer_put_iso(
        &self,
        dest: pertisk_types::NodeId,
        name: &str,
        path: &Path,
        size: u64,
    ) -> Result<(), DaemonError> {
        let file = tokio::fs::File::open(path).await?;
        let url = self
            .cluster
            .member_url(dest)
            .ok_or_else(|| DaemonError::Peer(format!("unknown node {dest}")))?;
        let response = self
            .http
            .put(format!(
                "{}/v1/peer/isos/{}",
                url.trim_end_matches('/'),
                urlencoding(name)
            ))
            .header("x-pertisk-peer", self.cluster.secret())
            .header("content-type", "application/octet-stream")
            .header("content-length", size)
            .body(file)
            .timeout(std::time::Duration::from_secs(30 * 60))
            .send()
            .await
            .map_err(|err| DaemonError::Peer(err.to_string()))?;
        if !response.status().is_success() {
            return Err(DaemonError::Peer(format!(
                "{}: {}",
                response.status(),
                response.text().await.unwrap_or_default()
            )));
        }
        Ok(())
    }

    pub fn iso_stat(&self, name: &str) -> (bool, u64) {
        match self.volumes.get_iso(name) {
            Ok(iso) if iso.path.is_file() => (true, iso.size_bytes),
            _ => (false, 0),
        }
    }

    pub fn accept_iso_file(&self, name: &str, src: &Path) -> Result<(), DaemonError> {
        if let Ok(existing) = self.volumes.get_iso(name) {
            let size = std::fs::metadata(src).map(|m| m.len()).unwrap_or(0);
            if existing.size_bytes == size {
                return Ok(());
            }
            self.volumes.delete_iso(name)?;
        }
        self.volumes.import_iso(src, Some(name.to_string()), None)?;
        Ok(())
    }

    /// Make sure `dest` has disk files before peer start/migrate (even when replica_count=1).
    async fn ensure_volumes_on_node(
        &self,
        vm: &VmRecord,
        dest: pertisk_types::NodeId,
    ) -> Result<(), DaemonError> {
        if dest == self.cluster.self_id() {
            return Ok(());
        }
        for disk in &vm.spec.disks {
            let Some(id) = disk.volume_id else {
                continue;
            };
            let Ok(mut vol) = self.volumes.get_volume(id) else {
                continue;
            };
            if vol.backend == StorageBackend::Rbd {
                continue;
            }
            if vol.backend == StorageBackend::Zfs {
                return Err(DaemonError::Peer(format!(
                    "volume {} is a ZFS zvol on this node and cannot move",
                    vol.name
                )));
            }
            if !vol.replicas.contains(&dest) {
                vol.replicas.push(dest);
                vol.replica_count = (vol.replicas.len() as u8).max(vol.replica_count);
                vol = self.volumes.put_record(vol)?;
                self.cluster.bump()?;
            }
            let _: VolumeRecord = self
                .peer_json(dest, "/v1/peer/volumes/ensure", &vol)
                .await
                .map_err(|err| {
                    DaemonError::Peer(format!("ensure volume {} on {dest}: {err}", vol.name))
                })?;
            if self.volumes.has_local(vol.id, vol.format) {
                let remote = self.peer_volume_stat_remote(dest, vol.id).await.ok();
                let remote_ready = remote.is_some_and(|stat| stat.exists && stat.size > 0);
                if !remote_ready {
                    self.peer_put_blob(dest, vol.id).await.map_err(|err| {
                        DaemonError::Peer(format!("sync volume {} to {dest}: {err}", vol.name))
                    })?;
                }
            }
        }
        Ok(())
    }

    /// Pull any missing local disks from a peer that holds a replica.
    async fn pull_missing_volumes(&self, vm: &VmRecord) -> Result<(), DaemonError> {
        let online = self.cluster.online_ids();
        let self_id = self.cluster.self_id();
        for disk in &vm.spec.disks {
            let Some(id) = disk.volume_id else {
                continue;
            };
            let Ok(mut vol) = self.volumes.get_volume(id) else {
                continue;
            };
            if vol.backend.external() {
                continue;
            }
            if self.volumes.has_local(vol.id, vol.format) {
                if !vol.replicas.contains(&self_id) {
                    vol.replicas.push(self_id);
                    vol.replica_count = (vol.replicas.len() as u8).max(vol.replica_count);
                    let _ = self.volumes.put_record(vol);
                }
                continue;
            }
            let mut sources: Vec<_> = vol
                .replicas
                .iter()
                .copied()
                .filter(|n| *n != self_id && online.contains(n))
                .collect();
            for n in &online {
                if *n != self_id && !sources.contains(n) {
                    sources.push(*n);
                }
            }
            let mut pulled = false;
            for src in sources {
                match self.peer_pull_blob(src, vol.id).await {
                    Ok(()) => {
                        if !vol.replicas.contains(&self_id) {
                            vol.replicas.push(self_id);
                            vol.replica_count = (vol.replicas.len() as u8).max(vol.replica_count);
                            let _ = self.volumes.put_record(vol.clone());
                        }
                        pulled = true;
                        break;
                    }
                    Err(err) => {
                        tracing::warn!(
                            volume = %vol.name,
                            from = %src,
                            error = %err,
                            "pull volume replica failed"
                        );
                    }
                }
            }
            if !pulled {
                return Err(DaemonError::Peer(format!(
                    "volume {} has no reachable replica for this node",
                    vol.name
                )));
            }
        }
        Ok(())
    }

    async fn sync_volume_replicas(&self, record: &VolumeRecord) {
        if record.backend.external() {
            return;
        }
        if !self.volumes.has_local(record.id, record.format) {
            return;
        }
        let online = self.cluster.online_ids();
        let has_remote = record
            .replicas
            .iter()
            .any(|replica| *replica != self.cluster.self_id() && online.contains(replica));
        if !has_remote {
            return;
        }
        for replica in &record.replicas {
            if *replica == self.cluster.self_id() {
                continue;
            }
            if !online.contains(replica) {
                continue;
            }
            if let Err(err) = self.peer_put_blob(*replica, record.id).await {
                tracing::warn!(
                    volume = %record.name,
                    peer = %replica,
                    error = %err,
                    "volume replica sync failed"
                );
            }
        }
    }

    async fn sync_vm_volumes(&self, vm: &VmRecord) {
        for disk in &vm.spec.disks {
            let Some(id) = disk.volume_id else {
                continue;
            };
            if let Ok(vol) = self.volumes.get_volume(id) {
                self.sync_volume_replicas(&vol).await;
            }
        }
    }

    async fn rebuild_volumes(&self) {
        let Ok(vols) = self.volumes.list_volumes() else {
            return;
        };
        let online = self.cluster.online_ids();
        for mut vol in vols {
            if vol.backend.external() {
                continue;
            }
            let attached = !self.volume_users(vol.id).unwrap_or_default().is_empty()
                || self.volume_is_backing(vol.id).unwrap_or(false);
            if !attached {
                // Leftover recovered/template disks must not be copied onto every node.
                continue;
            }
            vol.replicas.retain(|id| online.contains(id));
            let want = usize::from(replica_want(online.len(), vol.replica_count.max(1)));
            if vol.replicas.is_empty() {
                vol.replicas =
                    cluster::place_replicas(&online, want as u8, Some(self.cluster.self_id()));
            }
            while vol.replicas.len() < want {
                if let Some(extra) = online.iter().find(|id| !vol.replicas.contains(id)) {
                    vol.replicas.push(*extra);
                } else {
                    break;
                }
            }
            vol.replica_count = (vol.replicas.len() as u8).max(vol.replica_count);
            let _ = self.volumes.put_record(vol.clone());
            self.ensure_replicas(&vol).await;
            if self.volumes.has_local(vol.id, vol.format) {
                self.sync_volume_replicas(&vol).await;
            } else if let Some(src) = vol
                .replicas
                .iter()
                .copied()
                .find(|id| *id != self.cluster.self_id())
            {
                let _ = self.volumes.ensure_local(&vol);
                let _ = self.peer_pull_blob(src, vol.id).await;
            }
        }
    }

    async fn peer_put_blob(
        &self,
        dest: pertisk_types::NodeId,
        id: VolumeId,
    ) -> Result<(), DaemonError> {
        let rec = self.volumes.get_volume(id)?;
        if rec.backend.external() {
            return Ok(());
        }
        let path = rec.path.clone();
        if !path.is_file() {
            return Err(DaemonError::Peer(format!("local volume {id} missing")));
        }
        let local_len = tokio::fs::metadata(&path).await?.len();
        let allocated = allocated_bytes(&path);
        if local_len > 0
            && let Ok(stat) = self.peer_volume_stat_remote(dest, id).await
            && stat.exists
            && stat.size == local_len
        {
            return Ok(());
        }
        if let Ok(stat) = self.peer_volume_stat_remote(dest, id).await
            && let Some(free) = stat.free_bytes
        {
            const HEADROOM: u64 = 1024 * 1024 * 1024;
            if free < allocated.saturating_add(HEADROOM) {
                return Err(DaemonError::Capacity(format!(
                    "peer {dest} has {} MiB free; volume {} needs ~{} MiB allocated plus 1 GiB headroom",
                    free / (1024 * 1024),
                    rec.name,
                    allocated.div_ceil(1024 * 1024)
                )));
            }
        }
        let file = tokio::fs::File::open(&path).await?;
        let url = self
            .cluster
            .member_url(dest)
            .ok_or_else(|| DaemonError::Peer(format!("unknown node {dest}")))?;
        let response = self
            .http
            .put(format!(
                "{}/v1/peer/volumes/{id}/blob",
                url.trim_end_matches('/')
            ))
            .header("x-pertisk-peer", self.cluster.secret())
            .header("content-type", "application/octet-stream")
            .header("content-length", local_len)
            .header("x-pertisk-allocated", allocated)
            .body(file)
            .timeout(std::time::Duration::from_secs(30 * 60))
            .send()
            .await
            .map_err(|err| DaemonError::Peer(err.to_string()))?;
        if !response.status().is_success() {
            return Err(DaemonError::Peer(format!(
                "{}: {}",
                response.status(),
                response.text().await.unwrap_or_default()
            )));
        }
        Ok(())
    }

    async fn peer_volume_stat_remote(
        &self,
        dest: pertisk_types::NodeId,
        id: VolumeId,
    ) -> Result<RemoteVolumeStat, DaemonError> {
        let url = self
            .cluster
            .member_url(dest)
            .ok_or_else(|| DaemonError::Peer(format!("unknown node {dest}")))?;
        let response = self
            .http
            .get(format!(
                "{}/v1/peer/volumes/{id}/stat",
                url.trim_end_matches('/')
            ))
            .header("x-pertisk-peer", self.cluster.secret())
            .timeout(std::time::Duration::from_secs(8))
            .send()
            .await
            .map_err(|err| DaemonError::Peer(err.to_string()))?;
        if !response.status().is_success() {
            return Err(DaemonError::Peer(format!("{}", response.status())));
        }
        let value: serde_json::Value = response
            .json()
            .await
            .map_err(|err| DaemonError::Peer(err.to_string()))?;
        Ok(RemoteVolumeStat {
            exists: value
                .get("exists")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            size: value.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
            free_bytes: value.get("free_bytes").and_then(|v| v.as_u64()),
        })
    }

    async fn peer_pull_blob(
        &self,
        dest: pertisk_types::NodeId,
        id: VolumeId,
    ) -> Result<(), DaemonError> {
        let rec = self.volumes.get_volume(id)?;
        let url = self
            .cluster
            .member_url(dest)
            .ok_or_else(|| DaemonError::Peer(format!("unknown node {dest}")))?;
        let response = self
            .http
            .get(format!(
                "{}/v1/peer/volumes/{id}/blob",
                url.trim_end_matches('/')
            ))
            .header("x-pertisk-peer", self.cluster.secret())
            .timeout(std::time::Duration::from_secs(30 * 60))
            .send()
            .await
            .map_err(|err| DaemonError::Peer(err.to_string()))?;
        if !response.status().is_success() {
            return Err(DaemonError::Peer(format!("{}", response.status())));
        }
        let tmp = self.upload_tmp_path("peer-pull", rec.format.extension())?;
        if let Err(err) = stream_response_to_file(response, &tmp).await {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        let result = self.volumes.write_blob_from_path(id, &tmp);
        let _ = std::fs::remove_file(&tmp);
        result.map(|_| ()).map_err(Into::into)
    }

    async fn peer_delete_volume(
        &self,
        dest: pertisk_types::NodeId,
        id: VolumeId,
    ) -> Result<(), DaemonError> {
        let url = self
            .cluster
            .member_url(dest)
            .ok_or_else(|| DaemonError::Peer(format!("unknown node {dest}")))?;
        let _ = self
            .http
            .delete(format!(
                "{}/v1/peer/volumes/{id}",
                url.trim_end_matches('/')
            ))
            .header("x-pertisk-peer", self.cluster.secret())
            .send()
            .await;
        Ok(())
    }

    pub fn forget_member(&self, id: pertisk_types::NodeId) -> Result<(), DaemonError> {
        self.cluster.remove_member(id)
    }

    pub async fn leave_cluster(&self) -> Result<pertisk_types::ClusterStatus, DaemonError> {
        let self_id = self.cluster.self_id();
        let old_secret = self.cluster.secret();
        let peers = self.cluster.peer_urls_except_self();
        for (_id, url) in peers {
            let endpoint = format!("{}/v1/peer/forget", url.trim_end_matches('/'));
            let _ = self
                .http
                .post(&endpoint)
                .header("x-pertisk-peer", &old_secret)
                .json(&self_id)
                .timeout(std::time::Duration::from_secs(8))
                .send()
                .await;
        }
        self.cluster.reset_solo()?;
        self.cluster_status()
    }
}

async fn stream_response_to_file(
    response: reqwest::Response,
    dest: &Path,
) -> Result<u64, DaemonError> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::File::create(dest).await?;
    let mut stream = response.bytes_stream();
    let mut written = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|err| DaemonError::Peer(err.to_string()))?;
        write_sparse_chunk(&mut file, &mut written, &chunk).await?;
    }
    file.flush().await?;
    Ok(written)
}

pub(crate) async fn write_sparse_chunk(
    file: &mut tokio::fs::File,
    pos: &mut u64,
    chunk: &[u8],
) -> std::io::Result<()> {
    use tokio::io::{AsyncSeekExt, AsyncWriteExt};
    const BLOCK: usize = 64 * 1024;
    let mut off = 0;
    while off < chunk.len() {
        let end = (off + BLOCK).min(chunk.len());
        let piece = &chunk[off..end];
        if piece.iter().all(|&b| b == 0) {
            *pos += piece.len() as u64;
            file.set_len(*pos).await?;
            file.seek(std::io::SeekFrom::Start(*pos)).await?;
        } else {
            file.write_all(piece).await?;
            *pos += piece.len() as u64;
        }
        off = end;
    }
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct IncomingListen {
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nbd_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    exports: Vec<pertisk_vmm::MirrorExport>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct IncomingFinish {
    pub id: VmId,
}

fn urlencoding(name: &str) -> String {
    let mut out = String::new();
    for byte in name.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn free_tcp_port() -> Result<u16, DaemonError> {
    let listener = std::net::TcpListener::bind("0.0.0.0:0")
        .map_err(|err| DaemonError::Peer(format!("migration port: {err}")))?;
    listener
        .local_addr()
        .map(|addr| addr.port())
        .map_err(|err| DaemonError::Peer(err.to_string()))
}

fn migrate_host(url: &str) -> Result<String, DaemonError> {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let hostport = rest.split('/').next().unwrap_or(rest);
    let host = if let Some(end) = hostport.find(']') {
        hostport.get(1..end).unwrap_or("").to_string()
    } else {
        hostport.split(':').next().unwrap_or("").to_string()
    };
    if host.is_empty() {
        return Err(DaemonError::Peer(format!("no host in peer url {url}")));
    }
    Ok(host)
}

/// Ceph and ZFS snapshot names are a short token. A linked clone keeps this snap.
fn rbd_clone_snap(dest: &str) -> String {
    let token: String = dest
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .take(40)
        .collect();
    if token.is_empty() {
        "clone".into()
    } else {
        format!("clone-{token}")
    }
}

fn replica_want(online: usize, configured: u8) -> u8 {
    configured.max(1).min(online.max(1) as u8)
}

/// `rbd import` reads a raw file. Convert qcow2 first and tell the caller to delete it.
fn flatten_for_rbd(source: &Path, format: VolumeFormat) -> Result<(PathBuf, bool), DaemonError> {
    if format == VolumeFormat::Raw {
        return Ok((source.to_path_buf(), false));
    }
    let dest = source.with_extension("rbd-import.raw");
    let bin = pertisk_types::find_in_path("qemu-img").ok_or_else(|| {
        StorageError::Message("qemu-img is required to import a qcow2 image onto RBD".into())
    })?;
    let output = std::process::Command::new(bin)
        .args([
            "convert",
            "-f",
            format.as_str(),
            "-O",
            "raw",
            &source.display().to_string(),
            &dest.display().to_string(),
        ])
        .output()?;
    if output.status.success() {
        Ok((dest, true))
    } else {
        let _ = std::fs::remove_file(&dest);
        Err(StorageError::Message(format!(
            "qemu-img convert failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ))
        .into())
    }
}

/// Copy count is the volume's configured count. HA does not add extra file copies.
fn replica_want_ha(online: usize, configured: u8, _ha: bool) -> u8 {
    replica_want(online, configured)
}

/// Empty disk list can fail over. Any disk must be a Ceph RBD volume.
fn disks_are_ha_durable(
    disks: &[DiskSpec],
    lookup: impl Fn(VolumeId) -> Option<StorageBackend>,
) -> bool {
    if disks.is_empty() {
        return true;
    }
    disks.iter().all(|disk| {
        disk.volume_id
            .and_then(&lookup)
            .is_some_and(|backend| backend.ha_durable())
    })
}

#[derive(Clone, Copy, Debug)]
struct RemoteVolumeStat {
    exists: bool,
    size: u64,
    free_bytes: Option<u64>,
}

/// Fill / refresh NIC IPs from QEMU guest agent and/or the host neighbour table.
/// Returns true when the in-memory record changed (caller may persist).
fn enrich_observed_ips(vm: &mut VmRecord, run_dir: &Path) -> bool {
    let qga = run_dir.join(format!("{}.qga.sock", vm.id));
    let qga_ips = if vm.state == VmState::Running && qga.exists() {
        pertisk_vmm::qga_addrs_by_mac(&qga)
    } else {
        Default::default()
    };
    let serial_path = vm.serial_log.as_deref();
    let blocked = host_blocked_ipv4s();
    let single_nic = vm.spec.nets.iter().filter(|nic| nic.mac.is_some()).count() <= 1;
    let mut changed = false;
    for nic in &mut vm.spec.nets {
        let Some(mac) = nic.mac.as_deref() else {
            continue;
        };
        let want = pertisk_net::normalize_mac(mac);
        let observed_v4 = want
            .as_ref()
            .and_then(|want| {
                qga_ips
                    .ipv4
                    .iter()
                    .find(|(m, _)| m == want)
                    .map(|(_, ip)| ip.clone())
            })
            .or_else(|| pertisk_net::ipv4_for_mac(mac))
            .or_else(|| serial_path.and_then(|path| ipv4_from_serial_log(path, Some(mac))))
            .filter(|ip| is_guest_ipv4(ip) && !blocked.contains(ip));
        if nic
            .ip
            .as_deref()
            .is_some_and(|ip| blocked.contains(ip) || !is_guest_ipv4(ip))
        {
            nic.ip = None;
            changed = true;
        }
        let still_has_old = nic.ip.as_deref().is_some_and(|old| {
            want.as_ref()
                .is_some_and(|want| qga_ips.ipv4.iter().any(|(m, ip)| m == want && ip == old))
                || pertisk_net::ipv4_for_mac(mac).as_deref() == Some(old)
                || observed_v4.as_deref() == Some(old)
        });
        if let Some(ip) = observed_v4 {
            if nic.ip.as_deref() != Some(ip.as_str()) && !still_has_old {
                nic.ip = Some(ip);
                changed = true;
            }
        }
        let observed_v6 = {
            let mut candidates: Vec<String> = want
                .as_ref()
                .map(|want| {
                    qga_ips
                        .ipv6
                        .iter()
                        .filter(|(m, _)| m == want)
                        .map(|(_, ip)| ip.clone())
                        .collect()
                })
                .unwrap_or_default();
            let has_public = candidates.iter().any(|ip| {
                ip.parse::<std::net::Ipv6Addr>()
                    .ok()
                    .is_some_and(|addr| !addr.is_unique_local())
            });
            // A stored address is enough for the list. Ping only while IPv6 is still unknown
            // (`ping -6 -W 1` is a full second per guest and was blocking GET /v1/vms).
            if !has_public && nic.ipv6.as_deref().is_none_or(|ip| ip.is_empty()) {
                pertisk_net::probe_guest_ipv6_ll(mac);
                if let Some(ip) = pertisk_net::ipv6_for_mac(mac) {
                    candidates.push(ip);
                }
            }
            let has_public = candidates.iter().any(|ip| {
                ip.parse::<std::net::Ipv6Addr>()
                    .ok()
                    .is_some_and(|addr| !addr.is_unicast_link_local() && !addr.is_unique_local())
            });
            // Ubuntu often answers neither guest-agent nor ping, but cloud-init
            // still prints the SLAAC address on the serial console.
            if !has_public {
                if let Some(ip) =
                    serial_path.and_then(|path| ipv6_from_serial_log(path, Some(mac), single_nic))
                {
                    candidates.push(ip);
                }
            }
            pertisk_types::prefer_ipv6(candidates.clone()).or_else(|| candidates.into_iter().next())
        };
        if let Some(ip) = observed_v6 {
            if nic.ipv6.as_deref() != Some(ip.as_str()) {
                nic.ipv6 = Some(ip);
                changed = true;
            }
        }
    }
    changed
}

fn patch_nic_addrs(dest: &mut [NetSpec], src: &[NetSpec]) {
    for nic in dest {
        let matched = src.iter().find(|other| {
            match (
                nic.mac.as_deref().and_then(pertisk_net::normalize_mac),
                other.mac.as_deref().and_then(pertisk_net::normalize_mac),
            ) {
                (Some(a), Some(b)) if a == b => true,
                _ => nic.tap.is_some() && nic.tap == other.tap,
            }
        });
        let Some(other) = matched else {
            continue;
        };
        nic.ip = other.ip.clone();
        nic.ipv6 = other.ipv6.clone();
    }
}

/// Cloud images often print `https://A.B.C.D:9090/` (Cockpit) on the serial console.
/// Useful when ARP/neigh is cold (no ping on the host).
fn ipv4_from_serial_log(path: &Path, mac: Option<&str>) -> Option<String> {
    let data = std::fs::read(path).ok()?;
    let start = data.len().saturating_sub(64 * 1024);
    let text = String::from_utf8_lossy(&data[start..]);
    let mut from_device = None;
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        if !lower.contains("ci-info") {
            continue;
        }
        // Route dumps list the DHCP gateway; device rows use scope "global".
        if !lower.contains("global") {
            continue;
        }
        if let Some(mac) = mac {
            if !serial_line_has_mac(line, mac) {
                continue;
            }
        }
        for token in ipv4_tokens(line) {
            if is_guest_ipv4(token) {
                from_device = Some(token.to_string());
            }
        }
    }
    if from_device.is_some() {
        return from_device;
    }
    let mut labeled = None;
    for line in text.lines() {
        if let Some(ip) = labeled_addr(line, "ipv4 address for", mac, false) {
            if is_guest_ipv4(&ip) {
                labeled = Some(ip);
            }
        }
    }
    if labeled.is_some() {
        return labeled;
    }
    // Cockpit URLs have no MAC. Skip them when we know which NIC we want so a
    // previous guest's serial log cannot pin the wrong address.
    if mac.is_some() {
        return None;
    }
    let mut last = None;
    let mut rest = text.as_ref();
    while let Some(idx) = rest.find("://") {
        let after = &rest[idx + 3..];
        let host = after
            .split(|c| c == '/' || c == ':' || c == ' ' || c == '\n' || c == '\r' || c == '\'')
            .next()
            .unwrap_or("");
        if is_guest_ipv4(host) {
            last = Some(host.to_string());
        }
        rest = &after[host.len().min(after.len())..];
        if rest.is_empty() {
            break;
        }
    }
    last
}

/// The VM console is the guest serial log. TUI and the web UI already know the
/// public IPv6; write it here when the guest boot text never printed it.
fn note_public_ipv6_on_console(vm: &VmRecord) {
    let Some(path) = vm.serial_log.as_deref().or(vm.spec.serial_log.as_deref()) else {
        return;
    };
    let existing = serial_tail_text(path);
    let mut extra = String::new();
    for nic in &vm.spec.nets {
        let Some(ip) = nic
            .ipv6
            .as_deref()
            .map(str::trim)
            .filter(|ip| is_public_ipv6(ip))
        else {
            continue;
        };
        if existing.contains(ip) || extra.contains(ip) {
            continue;
        }
        extra.push_str("IPv6 address: ");
        extra.push_str(ip);
        extra.push('\n');
    }
    if extra.is_empty() {
        return;
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        use std::io::Write;
        let _ = file.write_all(extra.as_bytes());
    }
}

fn serial_tail_text(path: &Path) -> String {
    let Ok(data) = std::fs::read(path) else {
        return String::new();
    };
    let start = data.len().saturating_sub(64 * 1024);
    String::from_utf8_lossy(&data[start..]).into_owned()
}

fn is_public_ipv6(ip: &str) -> bool {
    let Ok(addr) = ip.parse::<std::net::Ipv6Addr>() else {
        return false;
    };
    !addr.is_loopback()
        && !addr.is_unspecified()
        && !addr.is_multicast()
        && !addr.is_unicast_link_local()
        && !addr.is_unique_local()
}

fn ipv6_from_serial_log(path: &Path, mac: Option<&str>, allow_without_mac: bool) -> Option<String> {
    let data = std::fs::read(path).ok()?;
    let start = data.len().saturating_sub(64 * 1024);
    let text = String::from_utf8_lossy(&data[start..]);
    let mut found = None;
    for line in text.lines() {
        if let Some(ip) = ipv6_on_serial_line(line, mac, allow_without_mac) {
            found = Some(ip);
        }
    }
    found
}

fn ipv6_on_serial_line(line: &str, mac: Option<&str>, allow_without_mac: bool) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let tagged = lower.contains("ipv6 address for");
    let ci = lower.contains("ci-info") && lower.contains("global");
    if !tagged && !ci {
        return None;
    }
    if !serial_line_mac_ok(line, mac, allow_without_mac) {
        return None;
    }
    if tagged {
        return labeled_addr(line, "ipv6 address for", mac, allow_without_mac)
            .and_then(|ip| pertisk_types::prefer_ipv6(std::iter::once(ip)));
    }
    pertisk_types::prefer_ipv6(ipv6_tokens(line))
}

/// `IPv4 address for enp0s5: 10.1.1.16` / `IPv6 address for enp0s5: 2405:...`.
/// The first colon separates the interface name from the address.
fn labeled_addr(
    line: &str,
    label: &str,
    mac: Option<&str>,
    allow_without_mac: bool,
) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let idx = lower.find(label)?;
    if !serial_line_mac_ok(line, mac, allow_without_mac) {
        return None;
    }
    let after = line[idx + label.len()..].trim_start();
    let (_, addr_part) = after.split_once(':')?;
    let token = addr_part
        .split_whitespace()
        .next()?
        .trim_matches(|c: char| c == ',' || c == ';' || c == '|');
    let addr = token.split('/').next().unwrap_or(token).trim();
    if addr.is_empty() {
        None
    } else {
        Some(addr.to_string())
    }
}

fn serial_line_mac_ok(line: &str, mac: Option<&str>, allow_without_mac: bool) -> bool {
    if line_has_any_mac(line) {
        return mac.is_some_and(|mac| serial_line_has_mac(line, mac));
    }
    allow_without_mac
}

fn line_has_any_mac(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    if bytes.len() < 17 {
        return false;
    }
    let mut i = 0;
    while i + 17 <= bytes.len() {
        if is_mac_at(bytes, i) {
            return true;
        }
        i += 1;
    }
    false
}

fn is_mac_at(bytes: &[u8], start: usize) -> bool {
    for part in 0..6 {
        let offset = start + part * 3;
        if !bytes[offset].is_ascii_hexdigit() || !bytes[offset + 1].is_ascii_hexdigit() {
            return false;
        }
        if part < 5 && bytes[offset + 2] != b':' && bytes[offset + 2] != b'-' {
            return false;
        }
    }
    true
}

fn ipv6_tokens(line: &str) -> Vec<String> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_hexdigit() || bytes[i] == b':' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_hexdigit() || bytes[i] == b':') {
                i += 1;
            }
            let token = line[start..i].trim_matches(':');
            if token.contains(':') {
                if let Some(ip) = pertisk_types::prefer_ipv6(std::iter::once(token)) {
                    out.push(ip);
                }
            }
        } else {
            i += 1;
        }
    }
    out
}

fn serial_line_has_mac(line: &str, mac: &str) -> bool {
    let Some(want) = pertisk_net::normalize_mac(mac) else {
        return false;
    };
    let lower = line.to_ascii_lowercase();
    if lower.contains(&want) {
        return true;
    }
    lower.contains(&want.replace(':', "-"))
}

fn ipv4_tokens(line: &str) -> impl Iterator<Item = &str> {
    line.split(|c: char| !c.is_ascii_digit() && c != '.')
        .filter(|t| !t.is_empty())
}

fn host_blocked_ipv4s() -> HashSet<String> {
    let mut out: HashSet<String> = probe_host_addrs().ipv4.into_iter().collect();
    if let Some(gw) = default_ipv4_gateway() {
        out.insert(gw);
    }
    out
}

fn default_ipv4_gateway() -> Option<String> {
    let output = std::process::Command::new("ip")
        .args(["-4", "route", "show", "default"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        let Some(via) = fields.iter().position(|f| *f == "via") else {
            continue;
        };
        let Some(ip) = fields.get(via + 1) else {
            continue;
        };
        if is_guest_ipv4(ip) {
            return Some((*ip).to_string());
        }
    }
    None
}

fn vm_needs_ip_probe(vm: &VmRecord) -> bool {
    // Always probe running guests so DHCP renewals after restart update inventory.
    vm.state == VmState::Running && vm.spec.nets.iter().any(|nic| nic.mac.is_some())
}

fn free_space_mib(path: &Path) -> Option<u64> {
    let probe = if path.exists() {
        path.to_path_buf()
    } else {
        path.parent().unwrap_or(Path::new("/")).to_path_buf()
    };
    let out = std::process::Command::new("df")
        .args(["-Pk", probe.to_str()?])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    // Filesystem 1024-blocks Used Available Capacity Mounted on
    let line = text.lines().nth(1)?;
    let avail_kb: u64 = line.split_whitespace().nth(3)?.parse().ok()?;
    Some(avail_kb / 1024)
}

fn host_memory_mib() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb / 1024);
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostPowerAction {
    Shutdown,
    Reboot,
}

impl HostPowerAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shutdown => "shutdown",
            Self::Reboot => "reboot",
        }
    }

    fn systemd_unit(self) -> &'static str {
        match self {
            Self::Shutdown => "poweroff",
            Self::Reboot => "reboot",
        }
    }
}

fn host_power_delay() -> std::time::Duration {
    if cfg!(test) {
        std::time::Duration::from_millis(50)
    } else {
        std::time::Duration::from_secs(1)
    }
}

/// `None` means skip (tests, or an explicit `skip` override).
///
/// During `cargo test`, a missing override never runs `systemctl` — tests often
/// run as root on a hypervisor.
fn host_power_argv(override_cmd: Option<&str>, action: HostPowerAction) -> Option<Vec<String>> {
    match override_cmd.map(str::trim) {
        Some("") | Some("skip") | Some("none") | Some("off") => None,
        Some(template) => {
            let expanded = template.replace("{action}", action.systemd_unit());
            let args: Vec<String> = expanded.split_whitespace().map(str::to_string).collect();
            if args.is_empty() { None } else { Some(args) }
        }
        None => {
            if cfg!(test) {
                return None;
            }
            Some(vec![
                "systemctl".into(),
                "--no-block".into(),
                "--no-wall".into(),
                action.systemd_unit().into(),
            ])
        }
    }
}

fn iso_is_cidata(disk: &DiskSpec) -> bool {
    disk.iso_name
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase()
        .contains("cidata")
        || disk
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("cidata")
}

fn iso_is_metal(disk: &DiskSpec) -> bool {
    let name = disk
        .iso_name
        .as_deref()
        .or_else(|| disk.path.file_name().and_then(|n| n.to_str()))
        .unwrap_or("")
        .to_ascii_lowercase();
    name.contains("talos") || name.contains("metal-amd") || name.contains("metal-arm")
}

fn parse_smtp_tls(raw: &str) -> Result<SmtpTls, DaemonError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "plain" => Ok(SmtpTls::Off),
        "starttls" | "start_tls" => Ok(SmtpTls::StartTls),
        "tls" | "ssl" | "wrapper" => Ok(SmtpTls::Tls),
        other => Err(DaemonError::Peer(format!(
            "invalid smtp_tls '{other}' (expected off|starttls|tls)"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::ControlStore;
    use pertisk_types::{
        AttachDiskRequest, AttachNicRequest, CreateNetworkRequest, CreateVmBackupRequest,
        CreateVmSnapshotRequest, CreateVolumeRequest, NodeRecord, RenameVolumeRequest,
        UpdateSnapshotRequest, UpdateVmBackupRequest, UpdateVmRequest, UpdateVolumeRequest, VmId,
        VolumeFormat, parse_size,
    };
    use pertisk_vmm::VmmBackend;

    fn service() -> (Service, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("vms.json")).unwrap();
        let volumes = VolumePool::open(dir.path().join("storage"), None).unwrap();
        let networks = NetworkPool::open(dir.path().join("net"), false).unwrap();
        let control = ControlStore::open(dir.path().join("control.db"), Some("admin")).unwrap();
        let config = HostConfig::default_for(dir.path());
        let vmm =
            VmmBackend::from_config(DriverKind::Mock, None, dir.path().join("run"), None).unwrap();
        (
            Service::new(
                vmm,
                store,
                volumes,
                networks,
                control,
                config,
                dir.path().to_path_buf(),
            ),
            dir,
        )
    }

    #[test]
    fn cluster_metrics_lists_every_member() {
        let (svc, _dir) = service();
        let peer = NodeRecord {
            id: NodeId::new(),
            name: "peer".into(),
            peer_url: "https://10.1.1.10:7443".into(),
            cpus: 8,
            memory_mib: 8192,
            ipv4: vec!["10.1.1.10".into()],
            ipv6: vec![],
        };
        svc.cluster.add_member(peer).unwrap();
        let metrics = svc.cluster_metrics().unwrap();
        assert_eq!(metrics.nodes.len(), 2, "{:?}", metrics.nodes);
        assert!(metrics.nodes.iter().any(|n| n.name == "peer"));
        assert!(
            metrics
                .nodes
                .iter()
                .any(|n| n.node_id == svc.cluster.self_id())
        );
    }

    #[test]
    fn replica_want_does_not_force_two_copies() {
        assert_eq!(replica_want(1, 2), 1);
        assert_eq!(replica_want(2, 1), 1);
        assert_eq!(replica_want(2, 2), 2);
        assert_eq!(replica_want(3, 2), 2);
        assert_eq!(replica_want_ha(2, 1, true), 1);
        assert_eq!(replica_want_ha(2, 1, false), 1);
        assert_eq!(replica_want_ha(1, 2, true), 1);
        assert!(disks_are_ha_durable(&[], |_| None));
        let local = VolumeId::new();
        let shared = VolumeId::new();
        let disk = |id| DiskSpec {
            path: PathBuf::from("/dev/null"),
            readonly: false,
            cdrom: false,
            volume_id: Some(id),
            iso_name: None,
        };
        assert!(!disks_are_ha_durable(&[disk(local)], |id| {
            (id == local).then_some(StorageBackend::Replica)
        }));
        assert!(disks_are_ha_durable(&[disk(shared)], |id| {
            (id == shared).then_some(StorageBackend::Rbd)
        }));
        assert!(!disks_are_ha_durable(&[disk(local), disk(shared)], |id| {
            if id == shared {
                Some(StorageBackend::Rbd)
            } else if id == local {
                Some(StorageBackend::Replica)
            } else {
                None
            }
        }));
    }

    fn spec(name: &str) -> VmSpec {
        VmSpec {
            name: name.into(),
            vcpus: 1,
            memory_mib: 512,
            kernel: None,
            cmdline: None,
            initramfs: None,
            firmware: None,
            disks: vec![],
            nets: vec![],
            serial_log: None,
            console_type: Default::default(),
            ha: true,
            autostart: false,
            autostart_delay: 0,
            autostart_order: 0,
            ssh_user: None,
            group: None,
            backup: None,
            snapshot: None,
            notes: None,
        }
    }

    fn vm_id(id: u64) -> VmId {
        id.to_string().parse().unwrap()
    }

    #[test]
    fn host_power_argv_skips_and_expands() {
        assert_eq!(host_power_argv(Some("skip"), HostPowerAction::Reboot), None);
        assert_eq!(
            host_power_argv(Some("touch /tmp/host-{action}"), HostPowerAction::Shutdown),
            Some(vec!["touch".into(), "/tmp/host-poweroff".into()])
        );
        assert_eq!(
            host_power_argv(Some("touch /tmp/host-{action}"), HostPowerAction::Reboot),
            Some(vec!["touch".into(), "/tmp/host-reboot".into()])
        );
        assert_eq!(host_power_argv(None, HostPowerAction::Reboot), None);
    }

    #[tokio::test]
    async fn create_start_stop_destroy() {
        let (svc, _dir) = service();
        let vm = svc.create(vm_id(100), spec("demo")).await.unwrap();
        assert_eq!(vm.state, VmState::Created);
        let vm = svc.start(vm.id).await.unwrap();
        assert_eq!(vm.state, VmState::Running);
        let chunk = svc.console_serial(vm.id, 0, 4096).unwrap();
        assert!(
            chunk.text.contains("started"),
            "expected boot serial, got {:?}",
            chunk.text
        );
        svc.write_console(vm.id, "help\n").await.unwrap();
        let mut echoed = false;
        for _ in 0..20 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let chunk = svc.console_serial(vm.id, 0, 4096).unwrap();
            if chunk.text.contains("help") {
                echoed = true;
                break;
            }
        }
        assert!(echoed, "console input was not captured");
        let vm = svc.stop(vm.id).await.unwrap();
        assert_eq!(vm.state, VmState::Stopped);
        svc.destroy(vm.id).await.unwrap();
        assert!(svc.get(vm.id).is_err());
    }

    #[tokio::test]
    async fn creates_guest_with_trimmed_notes() {
        let (svc, _dir) = service();
        let mut with_notes = spec("noted");
        with_notes.notes = Some("  staging api  ".into());
        let vm = svc.create(vm_id(109), with_notes).await.unwrap();
        assert_eq!(vm.spec.notes.as_deref(), Some("staging api"));
        let mut blank = spec("blank-notes");
        blank.notes = Some("   ".into());
        let cleared = svc.create(vm_id(110), blank).await.unwrap();
        assert_eq!(cleared.spec.notes, None);
        let mut too_long = spec("long-notes");
        too_long.notes = Some("x".repeat(501));
        let err = svc.create(vm_id(111), too_long).await.unwrap_err();
        assert!(err.to_string().contains("500"));
    }

    #[tokio::test]
    async fn create_template_stores_notes() {
        let (svc, _dir) = service();
        let vol = svc
            .create_volume(CreateVolumeRequest {
                name: "cloud-disk".into(),
                size_bytes: parse_size("1M").unwrap(),
                format: VolumeFormat::Raw,
                replicas: None,
                backend: None,
                notes: None,
            })
            .await
            .unwrap();
        let tpl = svc
            .create_template(CreateTemplateRequest {
                id: Some(vm_id(112)),
                name: "alma-cloud".into(),
                volume_id: vol.id,
                vcpus: Some(1),
                memory_mib: Some(512),
                console_type: None,
                notes: Some("  alma genericcloud  ".into()),
            })
            .await
            .unwrap();
        assert!(tpl.template);
        assert_eq!(tpl.spec.notes.as_deref(), Some("alma genericcloud"));
        let vol2 = svc
            .create_volume(CreateVolumeRequest {
                name: "cloud-disk-2".into(),
                size_bytes: parse_size("1M").unwrap(),
                format: VolumeFormat::Raw,
                replicas: None,
                backend: None,
                notes: None,
            })
            .await
            .unwrap();
        let err = svc
            .create_template(CreateTemplateRequest {
                id: Some(vm_id(113)),
                name: "long-tpl".into(),
                volume_id: vol2.id,
                vcpus: Some(1),
                memory_mib: Some(512),
                console_type: None,
                notes: Some("x".repeat(501)),
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"));
    }

    #[tokio::test]
    async fn define_template_ignores_host_ram() {
        let (svc, _dir) = service();
        let mut spec = spec("cloud-tpl");
        spec.memory_mib = 4096;
        let vm = svc.create(vm_id(100), spec).await.unwrap();
        assert_eq!(vm.spec.memory_mib, 4096);
        assert_eq!(vm.state, VmState::Created);
        let tpl = svc.convert_to_template(vm.id).await.unwrap();
        assert!(tpl.template);
    }

    #[tokio::test]
    async fn clone_defines_when_memory_exceeds_host() {
        let (svc, _dir) = service();
        let mut spec = spec("cloud-tpl");
        spec.memory_mib = 4096;
        let tpl = svc.create(vm_id(100), spec).await.unwrap();
        let tpl = svc.convert_to_template(tpl.id).await.unwrap();
        let guest = svc
            .clone_vm(
                tpl.id,
                CloneVmRequest {
                    id: Some(vm_id(101)),
                    name: "web-1".into(),
                    linked: false,
                    vcpus: None,
                    memory_mib: Some(4096),
                    ha: Some(false),
                    autostart: Some(false),
                    autostart_delay: None,
                    autostart_order: None,
                    group: None,
                    notes: None,
                    network_id: None,
                    ip: None,
                    dual_stack: false,
                    cloud_init: None,
                    disk_size_bytes: None,
                    start: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(guest.spec.name, "web-1");
        assert_eq!(guest.spec.memory_mib, 4096);
        assert_ne!(guest.state, VmState::Running);
        assert!(!guest.template);
    }

    #[tokio::test]
    async fn clone_attaches_default_nat_when_template_has_no_nic() {
        let (svc, _dir) = service();
        let net = svc
            .create_network(CreateNetworkRequest {
                name: "lan".into(),
                cidr: "10.88.0.0/24".into(),
                gateway: None,
                bridge: Some("vmbr0".into()),
                dhcp: true,
                isolate: true,
                mode: Default::default(),
                notes: None,
            })
            .unwrap();
        let tpl = svc.create(vm_id(100), spec("cloud-tpl")).await.unwrap();
        let tpl = svc.convert_to_template(tpl.id).await.unwrap();
        let guest = svc
            .clone_vm(
                tpl.id,
                CloneVmRequest {
                    id: Some(vm_id(101)),
                    name: "web-1".into(),
                    linked: false,
                    vcpus: None,
                    memory_mib: None,
                    ha: Some(false),
                    autostart: Some(false),
                    autostart_delay: None,
                    autostart_order: None,
                    group: None,
                    notes: None,
                    network_id: None,
                    ip: None,
                    dual_stack: false,
                    cloud_init: None,
                    disk_size_bytes: None,
                    start: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(guest.spec.nets.len(), 1);
        assert_eq!(guest.spec.nets[0].network_id, Some(net.id));
    }

    #[tokio::test]
    async fn clone_sets_notes_and_does_not_inherit_source_notes() {
        let (svc, _dir) = service();
        let mut tpl_spec = spec("cloud-tpl");
        tpl_spec.notes = Some("template note".into());
        let tpl = svc.create(vm_id(100), tpl_spec).await.unwrap();
        let tpl = svc.convert_to_template(tpl.id).await.unwrap();
        let without = svc
            .clone_vm(
                tpl.id,
                CloneVmRequest {
                    id: Some(vm_id(101)),
                    name: "plain".into(),
                    linked: false,
                    vcpus: None,
                    memory_mib: None,
                    ha: Some(false),
                    autostart: Some(false),
                    autostart_delay: None,
                    autostart_order: None,
                    group: None,
                    notes: None,
                    network_id: None,
                    ip: None,
                    dual_stack: false,
                    cloud_init: None,
                    disk_size_bytes: None,
                    start: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(without.spec.notes, None);
        let with = svc
            .clone_vm(
                tpl.id,
                CloneVmRequest {
                    id: Some(vm_id(102)),
                    name: "noted".into(),
                    linked: false,
                    vcpus: None,
                    memory_mib: None,
                    ha: Some(false),
                    autostart: Some(false),
                    autostart_delay: None,
                    autostart_order: None,
                    group: None,
                    notes: Some("  cloned web  ".into()),
                    network_id: None,
                    ip: None,
                    dual_stack: false,
                    cloud_init: None,
                    disk_size_bytes: None,
                    start: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(with.spec.notes.as_deref(), Some("cloned web"));
    }

    #[test]
    fn serial_log_uses_ci_info_address_not_gateway_or_netmask() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serial.log");
        std::fs::write(
            &path,
            "\
ci-info: +++++++++++++++++++++++++++++Net device info+++++++++++++++++++++++++++++
ci-info: | Device |  Up  |   Address    |      Mask     | Scope  |     Hw-Address    |
ci-info: |  ens3  | True |  10.1.1.42   | 255.255.255.0 | global | 52:54:00:2e:3b:6a |
ci-info: ++++++++++++++++++++++++++++++++Route info+++++++++++++++++++++++++++++++
ci-info: | Route | Destination |  Gateway  | Interface |
ci-info: |   0   |   0.0.0.0   | 10.1.1.10 |   ens3    |
",
        )
        .unwrap();
        assert_eq!(
            ipv4_from_serial_log(&path, Some("52:54:00:2e:3b:6a")).as_deref(),
            Some("10.1.1.42")
        );
        assert_eq!(ipv4_from_serial_log(&path, Some("52:54:00:00:00:01")), None);
    }

    #[test]
    fn serial_log_ignores_previous_guest_mac() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serial.log");
        std::fs::write(
            &path,
            "\
ci-info: |  ens3  | True |  10.1.1.168  | 255.255.255.0 | global | 52:54:00:11:11:11 |
ci-info: |  ens3  | True |  10.1.1.169  | 255.255.255.0 | global | 52:54:00:2e:3b:6a |
",
        )
        .unwrap();
        assert_eq!(
            ipv4_from_serial_log(&path, Some("52:54:00:2e:3b:6a")).as_deref(),
            Some("10.1.1.169")
        );
    }

    #[test]
    fn serial_log_prefers_later_ci_info_lease() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serial.log");
        std::fs::write(
            &path,
            "\
ci-info: |  ens3  | True |  10.1.1.173  | 255.255.255.0 | global | 52:54:00:2e:3b:6a |
ci-info: |  ens3  | True |  10.1.1.162  | 255.255.255.0 | global | 52:54:00:2e:3b:6a |
",
        )
        .unwrap();
        assert_eq!(
            ipv4_from_serial_log(&path, Some("52:54:00:2e:3b:6a")).as_deref(),
            Some("10.1.1.162")
        );
    }

    #[test]
    fn serial_log_reads_ipv6_when_the_line_has_no_mac() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serial.log");
        std::fs::write(
            &path,
            "\
IPv4 address for enp0s5: 10.1.1.16
IPv6 address for enp0s5: 2405:9800:b901:194c:5054:ff:fe79:37ca
",
        )
        .unwrap();
        assert_eq!(
            ipv6_from_serial_log(&path, Some("52:54:00:79:37:ca"), true).as_deref(),
            Some("2405:9800:b901:194c:5054:ff:fe79:37ca")
        );
        assert_eq!(
            ipv6_from_serial_log(&path, Some("52:54:00:79:37:ca"), false),
            None
        );
    }

    #[test]
    fn serial_log_reads_ipv6_ci_info_for_matching_mac() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serial.log");
        std::fs::write(
            &path,
            "\
ci-info: | enp0s5 | True | 2405:9800:b901:194c:5054:ff:fe79:37c4 | 64 | global | 52:54:00:79:37:c4 |
ci-info: | enp0s5 | True | fe80::5054:ff:fe79:37ca | 64 | link | 52:54:00:79:37:ca |
IPv6 address for enp0s5: 2405:9800:b901:194c:5054:ff:fe79:37ca 52:54:00:79:37:ca
",
        )
        .unwrap();
        assert_eq!(
            ipv6_from_serial_log(&path, Some("52:54:00:79:37:ca"), false).as_deref(),
            Some("2405:9800:b901:194c:5054:ff:fe79:37ca")
        );
        assert_eq!(
            ipv6_from_serial_log(&path, Some("52:54:00:79:37:c4"), false).as_deref(),
            Some("2405:9800:b901:194c:5054:ff:fe79:37c4")
        );
    }

    #[test]
    fn console_gains_public_ipv6_when_boot_text_omits_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serial.log");
        std::fs::write(&path, "IPv4 address for enp0s5: 10.1.1.16\n").unwrap();
        let mut spec = spec("ubuntu-1");
        spec.nets.push(NetSpec {
            network_id: None,
            tap: Some("tap0".into()),
            mac: Some("52:54:00:79:37:ca".into()),
            ip: Some("10.1.1.16".into()),
            ipv6: Some("2405:9800:b901:194c:5054:ff:fe79:37ca".into()),
            dual_stack: true,
        });
        spec.nets.push(NetSpec {
            network_id: None,
            tap: None,
            mac: Some("52:54:00:00:00:01".into()),
            ip: None,
            ipv6: Some("fe80::1".into()),
            dual_stack: false,
        });
        let vm = VmRecord {
            id: vm_id(101),
            spec,
            state: VmState::Running,
            pid: None,
            api_socket: None,
            serial_log: Some(path.clone()),
            console_socket: None,
            graphics_socket: None,
            last_error: None,
            node_id: None,
            template: false,
        };
        note_public_ipv6_on_console(&vm);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("IPv6 address: 2405:9800:b901:194c:5054:ff:fe79:37ca\n"),
            "{text}"
        );
        assert!(!text.contains("fe80::1"), "{text}");
        note_public_ipv6_on_console(&vm);
        let again = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, again);
    }

    #[tokio::test]
    async fn update_spec_when_stopped() {
        let (svc, _dir) = service();
        let vm = svc.create(vm_id(101), spec("demo")).await.unwrap();
        let vm = svc
            .update(
                vm.id,
                UpdateVmRequest {
                    name: Some("web".into()),
                    vcpus: Some(2),
                    memory_mib: Some(1024),
                    ha: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(vm.spec.name, "web");
        assert_eq!(vm.spec.vcpus, 2);
        assert_eq!(vm.spec.memory_mib, 1024);
        assert!(!vm.spec.ha);
        let vm = svc
            .update(
                vm.id,
                UpdateVmRequest {
                    group: Some(" web ".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(vm.spec.group.as_deref(), Some("web"));
        let vm = svc
            .update(
                vm.id,
                UpdateVmRequest {
                    group: Some("  ".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(vm.spec.group.is_none());
        let running = svc.start(vm.id).await.unwrap();
        let err = svc
            .update(
                running.id,
                UpdateVmRequest {
                    vcpus: Some(4),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, DaemonError::MustBeStopped(_, _)));
        let running = svc
            .update(
                running.id,
                UpdateVmRequest {
                    ha: Some(true),
                    notes: Some("  production web  ".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(running.spec.ha);
        assert_eq!(running.state, VmState::Running);
        assert_eq!(running.spec.notes.as_deref(), Some("production web"));
        let cleared = svc
            .update(
                running.id,
                UpdateVmRequest {
                    notes: Some("   ".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(cleared.spec.notes.is_none());
        let too_long = svc
            .update(
                running.id,
                UpdateVmRequest {
                    notes: Some("n".repeat(501)),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(too_long, DaemonError::Types(_)));
        let console_while_running = svc
            .update(
                running.id,
                UpdateVmRequest {
                    console_type: Some(ConsoleType::Graphics),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(
            console_while_running,
            DaemonError::MustBeStopped(_, "change console")
        ));
        svc.stop(running.id).await.unwrap();
        let graphics = svc
            .update(
                running.id,
                UpdateVmRequest {
                    console_type: Some(ConsoleType::Graphics),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(graphics.spec.console_type, ConsoleType::Graphics);
        let serial = svc
            .update(
                running.id,
                UpdateVmRequest {
                    console_type: Some(ConsoleType::Serial),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(serial.spec.console_type, ConsoleType::Serial);
        assert!(serial.graphics_socket.is_none());
    }

    #[test]
    fn set_ha_armed_toggles_cluster_status() {
        let (svc, _dir) = service();
        assert!(svc.cluster_status().unwrap().ha_armed);
        let status = svc.set_ha_armed(false).unwrap();
        assert!(!status.ha_armed);
        assert!(!svc.cluster_status().unwrap().ha_armed);
        assert!(svc.set_ha_armed(true).unwrap().ha_armed);
    }

    #[tokio::test]
    async fn drain_single_node_is_unschedulable() {
        let (svc, _dir) = service();
        let vm = svc.create(vm_id(210), spec("drain")).await.unwrap();
        svc.start(vm.id).await.unwrap();
        let err = svc.drain_node(None).await.unwrap_err();
        assert!(matches!(err, DaemonError::Unschedulable(_)));
    }

    #[tokio::test]
    async fn autostart_starts_existing_vm_on_tick() {
        let (svc, _dir) = service();
        let mut spec = spec("boot");
        spec.autostart = true;
        let vm = svc.create(vm_id(200), spec).await.unwrap();
        svc.created_this_boot.lock().unwrap().remove(&vm.id);
        svc.cluster_tick().await.unwrap();
        assert_eq!(svc.get(vm.id).unwrap().state, VmState::Running);
    }

    #[tokio::test]
    async fn autostart_skips_vm_created_this_boot() {
        let (svc, _dir) = service();
        let mut spec = spec("new");
        spec.autostart = true;
        let vm = svc.create(vm_id(201), spec).await.unwrap();
        svc.cluster_tick().await.unwrap();
        assert_eq!(svc.get(vm.id).unwrap().state, VmState::Created);
    }

    #[tokio::test]
    async fn autostart_respects_delay() {
        let (svc, _dir) = service();
        let mut spec = spec("later");
        spec.autostart = true;
        spec.autostart_delay = 3600;
        let vm = svc.create(vm_id(202), spec).await.unwrap();
        svc.created_this_boot.lock().unwrap().remove(&vm.id);
        svc.cluster_tick().await.unwrap();
        assert_eq!(svc.get(vm.id).unwrap().state, VmState::Created);
    }

    #[tokio::test]
    async fn restores_running_guest_after_hypervisor_gone() {
        let (svc, _dir) = service();
        let vm = svc.create(vm_id(210), spec("keep")).await.unwrap();
        let started = svc.start(vm.id).await.unwrap();
        assert_eq!(started.state, VmState::Running);
        svc.vmm.stop(&started).await.unwrap();
        let mut rec = svc.get(vm.id).unwrap();
        rec.state = VmState::Running;
        svc.store.upsert(rec).unwrap();
        svc.created_this_boot.lock().unwrap().remove(&vm.id);
        svc.cluster_tick().await.unwrap();
        assert_eq!(svc.get(vm.id).unwrap().state, VmState::Running);
    }

    #[tokio::test]
    async fn rejects_duplicate_name() {
        let (svc, _dir) = service();
        svc.create(vm_id(102), spec("demo")).await.unwrap();
        let err = svc.create(vm_id(103), spec("demo")).await.unwrap_err();
        assert!(matches!(err, DaemonError::NameTaken(_)));
    }

    #[tokio::test]
    async fn rejects_duplicate_id() {
        let (svc, _dir) = service();
        svc.create(vm_id(102), spec("one")).await.unwrap();
        let err = svc.create(vm_id(102), spec("two")).await.unwrap_err();
        assert!(matches!(err, DaemonError::IdTaken(_)));
    }

    #[tokio::test]
    async fn parallel_create_guest_allocates_distinct_ids() {
        let (svc, _dir) = service();
        let mut joins = Vec::new();
        for i in 0..12 {
            let svc = svc.clone();
            joins.push(tokio::spawn(async move {
                svc.create_guest(None, spec(&format!("p-{i}"))).await
            }));
        }
        let mut ids = HashSet::new();
        for j in joins {
            let rec = j.await.unwrap().unwrap();
            assert!(ids.insert(rec.id), "duplicate id {}", rec.id);
        }
        assert_eq!(ids.len(), 12);
    }

    #[tokio::test]
    async fn attach_volume_and_iso() {
        let (svc, dir) = service();
        let vm = svc.create(vm_id(104), spec("demo")).await.unwrap();
        let vol = svc
            .create_volume(CreateVolumeRequest {
                name: "root".into(),
                size_bytes: parse_size("8M").unwrap(),
                format: VolumeFormat::Raw,
                replicas: None,
                backend: None,
                notes: None,
            })
            .await
            .unwrap();
        let vm = svc
            .attach_disk(vm.id, AttachDiskRequest { volume_id: vol.id })
            .unwrap();
        assert_eq!(vm.spec.disks.len(), 1);
        assert_eq!(vm.spec.disks[0].volume_id, Some(vol.id));

        let iso_src = dir.path().join("os.iso");
        std::fs::write(&iso_src, b"iso").unwrap();
        svc.import_iso(ImportIsoRequest {
            path: iso_src,
            name: None,
            notes: None,
        })
        .unwrap();
        let vm = svc
            .attach_iso(
                vm.id,
                AttachIsoRequest {
                    iso: "os.iso".into(),
                },
            )
            .unwrap();
        assert_eq!(vm.spec.disks.len(), 2);
        assert!(svc.delete_volume(vol.id).await.is_err());
        svc.detach_disk(vm.id, vol.id).unwrap();
        svc.delete_volume(vol.id).await.unwrap();
    }

    #[tokio::test]
    async fn scheduled_backup_runs_while_stopped_and_prunes() {
        let (svc, _dir) = service();
        let vm = svc.create(vm_id(107), spec("sched")).await.unwrap();
        let vol = svc
            .create_volume(CreateVolumeRequest {
                name: "root".into(),
                size_bytes: parse_size("1M").unwrap(),
                format: VolumeFormat::Raw,
                replicas: None,
                backend: None,
                notes: None,
            })
            .await
            .unwrap();
        svc.attach_disk(vm.id, AttachDiskRequest { volume_id: vol.id })
            .unwrap();
        std::fs::write(&vol.path, b"disk-v1").unwrap();
        svc.set_backup_schedule(
            vm.id,
            SetBackupScheduleRequest {
                enabled: true,
                interval_hours: 1,
                keep: 2,
            },
        )
        .await
        .unwrap();
        svc.run_due_backup_schedules().await;
        let first = svc.list_vm_backups(vm.id).unwrap();
        assert_eq!(first.len(), 1);
        assert!(first[0].notes.as_deref() == Some("scheduled"));
        let last = svc.get(vm.id).unwrap().spec.backup.unwrap().last_run_unix;
        assert!(last > 0);
        svc.run_due_backup_schedules().await;
        assert_eq!(svc.list_vm_backups(vm.id).unwrap().len(), 1);
        std::fs::write(&vol.path, b"disk-v2").unwrap();
        let mut rec = svc.get(vm.id).unwrap();
        rec.spec.backup.as_mut().unwrap().last_run_unix = 1;
        svc.store.upsert(rec).unwrap();
        svc.run_due_backup_schedules().await;
        assert_eq!(svc.list_vm_backups(vm.id).unwrap().len(), 2);
        std::fs::write(&vol.path, b"disk-v3").unwrap();
        let mut rec = svc.get(vm.id).unwrap();
        rec.spec.backup.as_mut().unwrap().last_run_unix = 1;
        svc.store.upsert(rec).unwrap();
        svc.run_due_backup_schedules().await;
        assert_eq!(svc.list_vm_backups(vm.id).unwrap().len(), 2);
        svc.start(vm.id).await.unwrap();
        let mut rec = svc.get(vm.id).unwrap();
        rec.spec.backup.as_mut().unwrap().last_run_unix = 1;
        svc.store.upsert(rec).unwrap();
        svc.run_due_backup_schedules().await;
        assert_eq!(svc.list_vm_backups(vm.id).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn scheduled_snapshot_runs_and_prunes_automatic_names() {
        let (svc, _dir) = service();
        let vm = svc.create(vm_id(108), spec("snaps")).await.unwrap();
        let vol = svc
            .create_volume(CreateVolumeRequest {
                name: "root".into(),
                size_bytes: parse_size("1M").unwrap(),
                format: VolumeFormat::Raw,
                replicas: None,
                backend: None,
                notes: None,
            })
            .await
            .unwrap();
        svc.attach_disk(vm.id, AttachDiskRequest { volume_id: vol.id })
            .unwrap();
        std::fs::write(&vol.path, b"disk-v1").unwrap();
        svc.set_snapshot_schedule(
            vm.id,
            SetSnapshotScheduleRequest {
                enabled: true,
                interval_hours: 1,
                keep: 2,
            },
        )
        .await
        .unwrap();
        svc.run_due_snapshot_schedules().await;
        let first = svc.volumes.get_volume(vol.id).unwrap();
        assert_eq!(first.snapshots.len(), 1);
        assert!(first.snapshots[0].name.starts_with("sched-"));
        let last = svc.get(vm.id).unwrap().spec.snapshot.unwrap().last_run_unix;
        assert!(last > 0);
        svc.run_due_snapshot_schedules().await;
        assert_eq!(svc.volumes.get_volume(vol.id).unwrap().snapshots.len(), 1);
        let mut rec = svc.get(vm.id).unwrap();
        rec.spec.snapshot.as_mut().unwrap().last_run_unix = 1;
        svc.store.upsert(rec).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(1));
        svc.run_due_snapshot_schedules().await;
        assert_eq!(svc.volumes.get_volume(vol.id).unwrap().snapshots.len(), 2);
        let mut rec = svc.get(vm.id).unwrap();
        rec.spec.snapshot.as_mut().unwrap().last_run_unix = 1;
        svc.store.upsert(rec).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(1));
        svc.run_due_snapshot_schedules().await;
        let snaps = svc.volumes.get_volume(vol.id).unwrap().snapshots;
        assert_eq!(snaps.len(), 2);
        assert!(snaps.iter().all(|snap| snap.name.starts_with("sched-")));
        std::thread::sleep(std::time::Duration::from_secs(1));
        let mut rec = svc.get(vm.id).unwrap();
        rec.state = VmState::Running;
        rec.spec.snapshot.as_mut().unwrap().last_run_unix = 1;
        svc.store.upsert(rec).unwrap();
        svc.run_due_snapshot_schedules().await;
        assert_eq!(svc.volumes.get_volume(vol.id).unwrap().snapshots.len(), 2);
        assert_eq!(
            svc.get(vm.id).unwrap().spec.snapshot.unwrap().last_run_unix,
            1
        );
    }

    #[tokio::test]
    async fn removes_one_guest_snapshot_and_keeps_the_rest() {
        let (svc, _dir) = service();
        let vm = svc.create(vm_id(109), spec("snap-rm")).await.unwrap();
        let vol = svc
            .create_volume(CreateVolumeRequest {
                name: "root".into(),
                size_bytes: parse_size("1M").unwrap(),
                format: VolumeFormat::Raw,
                replicas: None,
                backend: None,
                notes: None,
            })
            .await
            .unwrap();
        svc.attach_disk(vm.id, AttachDiskRequest { volume_id: vol.id })
            .unwrap();
        std::fs::write(&vol.path, b"disk").unwrap();
        svc.snapshot_volume(
            vol.id,
            SnapshotRequest {
                name: "keep-me".into(),
                notes: None,
            },
        )
        .await
        .unwrap();
        svc.snapshot_volume(
            vol.id,
            SnapshotRequest {
                name: "drop-me".into(),
                notes: None,
            },
        )
        .await
        .unwrap();
        svc.delete_vm_snapshot(vm.id, "drop-me").await.unwrap();
        let names: Vec<_> = svc
            .volumes
            .get_volume(vol.id)
            .unwrap()
            .snapshots
            .into_iter()
            .map(|snap| snap.name)
            .collect();
        assert_eq!(names, vec!["keep-me".to_string()]);
        let missing = svc.delete_vm_snapshot(vm.id, "drop-me").await.unwrap_err();
        assert!(matches!(
            missing,
            DaemonError::Storage(StorageError::SnapshotNotFound(_))
        ));
        let record = svc.delete_volume_snapshot(vol.id, "keep-me").await.unwrap();
        assert!(record.snapshots.is_empty());
    }

    #[tokio::test]
    async fn guest_snapshot_stores_notes_and_rolls_every_disk_back() {
        let (svc, _dir) = service();
        let vm = svc.create(vm_id(110), spec("snap-notes")).await.unwrap();
        let root = svc
            .create_volume(CreateVolumeRequest {
                name: "root".into(),
                size_bytes: parse_size("1M").unwrap(),
                format: VolumeFormat::Raw,
                replicas: None,
                backend: None,
                notes: None,
            })
            .await
            .unwrap();
        let data = svc
            .create_volume(CreateVolumeRequest {
                name: "data".into(),
                size_bytes: parse_size("1M").unwrap(),
                format: VolumeFormat::Raw,
                replicas: None,
                backend: None,
                notes: None,
            })
            .await
            .unwrap();
        svc.attach_disk(vm.id, AttachDiskRequest { volume_id: root.id })
            .unwrap();
        svc.attach_disk(vm.id, AttachDiskRequest { volume_id: data.id })
            .unwrap();
        std::fs::write(&root.path, b"root-v1").unwrap();
        std::fs::write(&data.path, b"data-v1").unwrap();
        let records = svc
            .create_vm_snapshot(
                vm.id,
                CreateVmSnapshotRequest {
                    name: "pre".into(),
                    notes: Some("  Before kernel upgrade  ".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(records.len(), 2);
        for id in [root.id, data.id] {
            let snap = &svc.volumes.get_volume(id).unwrap().snapshots[0];
            assert_eq!(snap.name, "pre");
            assert_eq!(snap.notes.as_deref(), Some("Before kernel upgrade"));
        }
        let too_long = svc
            .create_vm_snapshot(
                vm.id,
                CreateVmSnapshotRequest {
                    name: "too-long".into(),
                    notes: Some("x".repeat(501)),
                },
            )
            .await
            .unwrap_err();
        assert!(too_long.to_string().contains("500"));
        std::fs::write(&root.path, b"root-v2").unwrap();
        std::fs::write(&data.path, b"data-v2").unwrap();
        svc.start(vm.id).await.unwrap();
        let running = svc.restore_vm_snapshot(vm.id, "pre").await.unwrap_err();
        assert!(matches!(running, DaemonError::MustBeStopped(_, "restore")));
        svc.stop(vm.id).await.unwrap();
        svc.restore_vm_snapshot(vm.id, "pre").await.unwrap();
        assert_eq!(std::fs::read(&root.path).unwrap(), b"root-v1");
        assert_eq!(std::fs::read(&data.path).unwrap(), b"data-v1");
        assert_eq!(
            svc.volumes.get_volume(root.id).unwrap().snapshots[0]
                .notes
                .as_deref(),
            Some("Before kernel upgrade")
        );
        let updated = svc
            .update_vm_snapshot(
                vm.id,
                "pre",
                UpdateSnapshotRequest {
                    notes: Some("  After fix  ".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(updated.len(), 2);
        for id in [root.id, data.id] {
            assert_eq!(
                svc.volumes.get_volume(id).unwrap().snapshots[0]
                    .notes
                    .as_deref(),
                Some("After fix")
            );
        }
        let cleared = svc
            .update_vm_snapshot(
                vm.id,
                "pre",
                UpdateSnapshotRequest {
                    notes: Some("   ".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(cleared[0].snapshots[0].notes, None);
        let missing = svc.restore_vm_snapshot(vm.id, "gone").await.unwrap_err();
        assert!(matches!(
            missing,
            DaemonError::Storage(StorageError::SnapshotNotFound(_))
        ));
    }

    #[tokio::test]
    async fn clone_from_snapshot_copies_that_point_and_leaves_the_source() {
        let (svc, _dir) = service();
        let vm = svc.create(vm_id(111), spec("snap-src")).await.unwrap();
        let root = svc
            .create_volume(CreateVolumeRequest {
                name: "root".into(),
                size_bytes: parse_size("1M").unwrap(),
                format: VolumeFormat::Raw,
                replicas: None,
                backend: None,
                notes: None,
            })
            .await
            .unwrap();
        let data = svc
            .create_volume(CreateVolumeRequest {
                name: "data".into(),
                size_bytes: parse_size("1M").unwrap(),
                format: VolumeFormat::Raw,
                replicas: None,
                backend: None,
                notes: None,
            })
            .await
            .unwrap();
        svc.attach_disk(vm.id, AttachDiskRequest { volume_id: root.id })
            .unwrap();
        svc.attach_disk(vm.id, AttachDiskRequest { volume_id: data.id })
            .unwrap();
        std::fs::write(&root.path, b"root-v1").unwrap();
        std::fs::write(&data.path, b"data-v1").unwrap();
        svc.create_vm_snapshot(
            vm.id,
            CreateVmSnapshotRequest {
                name: "pre".into(),
                notes: Some("Before the change".into()),
            },
        )
        .await
        .unwrap();
        std::fs::write(&root.path, b"root-v2").unwrap();
        std::fs::write(&data.path, b"data-v2").unwrap();
        let mut running = svc.get(vm.id).unwrap();
        running.state = VmState::Running;
        svc.store.upsert(running).unwrap();
        let copy = svc
            .clone_vm_from_snapshot(
                vm.id,
                "pre",
                CloneVmSnapshotRequest {
                    id: Some(vm_id(112)),
                    name: "snap-copy".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(copy.id, vm_id(112));
        assert_eq!(copy.spec.name, "snap-copy");
        assert_eq!(copy.state, VmState::Created);
        assert_eq!(svc.get(vm.id).unwrap().state, VmState::Running);
        assert_eq!(std::fs::read(&root.path).unwrap(), b"root-v2");
        assert_eq!(std::fs::read(&data.path).unwrap(), b"data-v2");
        assert_eq!(
            svc.volumes.get_volume(root.id).unwrap().snapshots[0]
                .notes
                .as_deref(),
            Some("Before the change")
        );
        let disks = copy
            .spec
            .disks
            .iter()
            .filter(|disk| !disk.cdrom)
            .filter_map(|disk| disk.volume_id)
            .collect::<Vec<_>>();
        assert_eq!(disks.len(), 2);
        let mut bodies = Vec::new();
        for id in disks {
            let vol = svc.volumes.get_volume(id).unwrap();
            assert!(vol.snapshots.is_empty());
            bodies.push(std::fs::read(&vol.path).unwrap());
        }
        bodies.sort();
        assert_eq!(bodies, vec![b"data-v1".to_vec(), b"root-v1".to_vec()]);
        let missing = svc
            .clone_vm_from_snapshot(
                vm.id,
                "gone",
                CloneVmSnapshotRequest {
                    id: None,
                    name: "nope".into(),
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(
            missing,
            DaemonError::Storage(StorageError::Message(_))
        ));
    }

    #[tokio::test]
    async fn restores_a_stopped_guest_backup() {
        let (svc, _dir) = service();
        let vm = svc.create(vm_id(106), spec("backup")).await.unwrap();
        let vol = svc
            .create_volume(CreateVolumeRequest {
                name: "root".into(),
                size_bytes: parse_size("1M").unwrap(),
                format: VolumeFormat::Raw,
                replicas: None,
                backend: None,
                notes: None,
            })
            .await
            .unwrap();
        svc.attach_disk(vm.id, AttachDiskRequest { volume_id: vol.id })
            .unwrap();
        std::fs::write(&vol.path, b"original-disk").unwrap();
        let backup = svc
            .create_vm_backup(vm.id, CreateVmBackupRequest::default())
            .await
            .unwrap();
        std::fs::write(&vol.path, b"changed-disk").unwrap();
        svc.start(vm.id).await.unwrap();
        let err = svc.restore_vm_backup(vm.id, &backup.id).await.unwrap_err();
        assert!(matches!(err, DaemonError::MustBeStopped(_, "restore")));
        svc.stop(vm.id).await.unwrap();
        svc.restore_vm_backup(vm.id, &backup.id).await.unwrap();
        let got = std::fs::read(&vol.path).unwrap();
        assert_eq!(got, b"original-disk");
        let missing = svc.restore_vm_backup(vm.id, "missing").await.unwrap_err();
        assert!(matches!(missing, DaemonError::BackupNotFound(_)));
    }

    #[tokio::test]
    async fn updates_and_clears_backup_notes() {
        let (svc, _dir) = service();
        let vm = svc.create(vm_id(108), spec("notes")).await.unwrap();
        let vol = svc
            .create_volume(CreateVolumeRequest {
                name: "root".into(),
                size_bytes: parse_size("1M").unwrap(),
                format: VolumeFormat::Raw,
                replicas: None,
                backend: None,
                notes: None,
            })
            .await
            .unwrap();
        svc.attach_disk(vm.id, AttachDiskRequest { volume_id: vol.id })
            .unwrap();
        std::fs::write(&vol.path, b"disk").unwrap();
        let backup = svc
            .create_vm_backup(
                vm.id,
                CreateVmBackupRequest {
                    notes: Some("  initial  ".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(backup.notes.as_deref(), Some("initial"));
        let updated = svc
            .update_vm_backup(
                vm.id,
                &backup.id,
                UpdateVmBackupRequest {
                    name: Some("  pre-upgrade  ".into()),
                    notes: Some("  before upgrade  ".into()),
                },
            )
            .unwrap();
        assert_eq!(updated.name, "pre-upgrade");
        assert_eq!(updated.notes.as_deref(), Some("before upgrade"));
        assert_eq!(updated.id, backup.id);
        let cleared = svc
            .update_vm_backup(
                vm.id,
                &backup.id,
                UpdateVmBackupRequest {
                    name: None,
                    notes: Some("   ".into()),
                },
            )
            .unwrap();
        assert_eq!(cleared.notes, None);
        assert_eq!(cleared.name, "pre-upgrade");
        let too_long = "x".repeat(501);
        let err = svc
            .update_vm_backup(
                vm.id,
                &backup.id,
                UpdateVmBackupRequest {
                    name: None,
                    notes: Some(too_long.clone()),
                },
            )
            .unwrap_err();
        assert!(err.to_string().contains("500"));
        let create_too_long = svc
            .create_vm_backup(
                vm.id,
                CreateVmBackupRequest {
                    notes: Some(too_long),
                },
            )
            .await
            .unwrap_err();
        assert!(create_too_long.to_string().contains("500"));
        let other = svc
            .create_vm_backup(vm.id, CreateVmBackupRequest { notes: None })
            .await
            .unwrap();
        let taken = svc
            .update_vm_backup(
                vm.id,
                &other.id,
                UpdateVmBackupRequest {
                    name: Some("pre-upgrade".into()),
                    notes: None,
                },
            )
            .unwrap_err();
        assert!(matches!(taken, DaemonError::NameTaken(_)));
        let blank = svc
            .update_vm_backup(
                vm.id,
                &backup.id,
                UpdateVmBackupRequest {
                    name: Some("   ".into()),
                    notes: None,
                },
            )
            .unwrap_err();
        assert!(blank.to_string().contains("required"));
    }

    #[tokio::test]
    async fn renames_a_local_volume_and_refuses_a_taken_name() {
        let (svc, _dir) = service();
        let a = svc
            .create_volume(CreateVolumeRequest {
                name: "disk-a".into(),
                size_bytes: parse_size("1M").unwrap(),
                format: VolumeFormat::Raw,
                replicas: None,
                backend: None,
                notes: None,
            })
            .await
            .unwrap();
        let b = svc
            .create_volume(CreateVolumeRequest {
                name: "disk-b".into(),
                size_bytes: parse_size("1M").unwrap(),
                format: VolumeFormat::Raw,
                replicas: None,
                backend: None,
                notes: None,
            })
            .await
            .unwrap();
        let renamed = svc
            .rename_volume(
                a.id,
                RenameVolumeRequest {
                    name: "  root-disk  ".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(renamed.name, "root-disk");
        assert_eq!(renamed.path, a.path);
        let taken = svc
            .rename_volume(
                b.id,
                RenameVolumeRequest {
                    name: "root-disk".into(),
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(
            taken,
            DaemonError::Storage(StorageError::NameTaken(_))
        ));
        let same = svc
            .rename_volume(
                a.id,
                RenameVolumeRequest {
                    name: "root-disk".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(same.name, "root-disk");
    }

    #[tokio::test]
    async fn sets_and_clears_volume_notes() {
        let (svc, _dir) = service();
        let vol = svc
            .create_volume(CreateVolumeRequest {
                name: "disk-a".into(),
                size_bytes: parse_size("1M").unwrap(),
                format: VolumeFormat::Raw,
                replicas: None,
                backend: None,
                notes: Some("  prod data  ".into()),
            })
            .await
            .unwrap();
        assert_eq!(vol.notes.as_deref(), Some("prod data"));
        let updated = svc
            .update_volume(
                vol.id,
                UpdateVolumeRequest {
                    notes: Some("  staging  ".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(updated.notes.as_deref(), Some("staging"));
        let cleared = svc
            .update_volume(
                vol.id,
                UpdateVolumeRequest {
                    notes: Some("   ".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(cleared.notes, None);
        let too_long = "x".repeat(501);
        let err = svc
            .update_volume(
                vol.id,
                UpdateVolumeRequest {
                    notes: Some(too_long),
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"));
    }

    #[tokio::test]
    async fn destroy_deletes_exclusive_volume() {
        let (svc, _dir) = service();
        let vm = svc.create(vm_id(105), spec("demo")).await.unwrap();
        let vol = svc
            .create_volume(CreateVolumeRequest {
                name: "root".into(),
                size_bytes: parse_size("8M").unwrap(),
                format: VolumeFormat::Raw,
                replicas: None,
                backend: None,
                notes: None,
            })
            .await
            .unwrap();
        svc.attach_disk(vm.id, AttachDiskRequest { volume_id: vol.id })
            .unwrap();
        svc.destroy(vm.id).await.unwrap();
        assert!(svc.get_volume(vol.id).is_err());
    }

    #[tokio::test]
    async fn destroy_leaves_unattached_volume() {
        let (svc, _dir) = service();
        let vm = svc.create(vm_id(106), spec("demo")).await.unwrap();
        let vol = svc
            .create_volume(CreateVolumeRequest {
                name: "spare".into(),
                size_bytes: parse_size("8M").unwrap(),
                format: VolumeFormat::Raw,
                replicas: None,
                backend: None,
                notes: None,
            })
            .await
            .unwrap();
        svc.destroy(vm.id).await.unwrap();
        assert!(svc.get_volume(vol.id).is_ok());
    }

    #[tokio::test]
    async fn attach_nic_and_console() {
        let (svc, _dir) = service();
        let vm = svc.create(vm_id(107), spec("demo")).await.unwrap();
        let net = svc
            .create_network(CreateNetworkRequest {
                name: "lan".into(),
                cidr: "10.88.0.0/24".into(),
                gateway: None,
                bridge: Some("vmbr0".into()),
                dhcp: true,
                isolate: true,
                mode: Default::default(),
                notes: None,
            })
            .unwrap();
        let vm = svc
            .attach_nic(
                vm.id,
                AttachNicRequest {
                    network_id: net.id,
                    ip: None,
                    dual_stack: false,
                },
            )
            .unwrap();
        assert_eq!(vm.spec.nets.len(), 1);
        assert_eq!(vm.spec.nets[0].ip.as_deref(), Some("10.88.0.2"));
        let vm = svc.start(vm.id).await.unwrap();
        let chunk = svc.console_serial(vm.id, 0, 4096).unwrap();
        assert!(chunk.text.contains("started"));
        svc.stop(vm.id).await.unwrap();
        svc.detach_nic(vm.id, vm.spec.nets[0].tap.as_deref().unwrap())
            .unwrap();
        svc.delete_network(net.id).unwrap();
    }

    #[test]
    fn live_snapshot_plan_matches_the_disk() {
        assert!(matches!(
            running_snapshot_plan(
                StorageBackend::Rbd,
                VolumeFormat::Raw,
                DriverKind::Qemu,
                None
            ),
            RunningSnapshot::Storage
        ));
        assert!(matches!(
            running_snapshot_plan(
                StorageBackend::Zfs,
                VolumeFormat::Raw,
                DriverKind::Mock,
                None
            ),
            RunningSnapshot::Storage
        ));
        assert!(matches!(
            running_snapshot_plan(
                StorageBackend::Replica,
                VolumeFormat::Raw,
                DriverKind::Qemu,
                Some("disk0".into())
            ),
            RunningSnapshot::Refuse(_)
        ));
        assert!(matches!(
            running_snapshot_plan(
                StorageBackend::Replica,
                VolumeFormat::Qcow2,
                DriverKind::Mock,
                Some("disk0".into())
            ),
            RunningSnapshot::Refuse(_)
        ));
        match running_snapshot_plan(
            StorageBackend::Replica,
            VolumeFormat::Qcow2,
            DriverKind::Qemu,
            Some("disk1".into()),
        ) {
            RunningSnapshot::Qemu { device } => assert_eq!(device, "disk1"),
            other => panic!("expected qemu snapshot, got {other:?}"),
        }
    }
}
