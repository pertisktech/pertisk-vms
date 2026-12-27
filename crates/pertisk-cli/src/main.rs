use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use pertisk_api::{
    AuditEvent, ChangePasswordRequest, CreateUserRequest, CreateVmRequest, LoginRequest, Role,
    TaskRecord, TokenResponse, UpdateUserRequest, UserRecord,
};
use pertisk_types::{
    AddRepositoryRequest, AptActionResult, AptRepository, AttachDiskRequest, AttachIsoRequest,
    AttachNicRequest, CloneVmRequest, CloneVmSnapshotRequest, CloneVolumeRequest, CloudInitConfig,
    CloudInitIsoRequest, ClusterStatus, ConsoleInfo, ConsoleType, CreateNetworkRequest,
    CreateTemplateRequest, CreateVmBackupRequest, CreateVmSnapshotRequest, CreateVolumeRequest,
    DEFAULT_LISTEN, DiskSpec, DrainRequest, HostInfo, HostPowerResult, ImportIsoRequest, IsoRecord,
    JoinClusterRequest, MigrateRequest, NetworkId, NetworkRecord, RenameNetworkRequest,
    RenameVolumeRequest, ResizeVolumeRequest, SerialChunk, SetBackupScheduleRequest,
    SetHaArmedRequest, SetRepositoryRequest, SetSnapshotScheduleRequest, SnapshotRequest,
    UpdateIsoRequest, UpdateNetworkRequest, UpdateSnapshotRequest, UpdateVmBackupRequest,
    UpdateVmRequest, UpdateVolumeRequest, UpdatesStatus, VmBackupRecord, VmId, VmRecord, VmSpec,
    VolumeFormat, VolumeId, VolumeRecord, default_home, format_size, parse_size,
};

#[derive(Debug, Parser)]
#[command(name = "pertisk", about = "Operator CLI for Pertisk Vms", version)]
struct Cli {
    #[arg(long, env = "PERTISK_URL", default_value = "http://127.0.0.1:7480")]
    url: String,
    /// Skip TLS certificate verification (self-signed appliance certs).
    #[arg(long, env = "PERTISK_TLS_INSECURE")]
    insecure: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show hypervisor host capabilities, or power this node off/reboot.
    Host {
        #[command(subcommand)]
        command: Option<HostCommand>,
    },
    /// Sign in and store an API token.
    Login {
        #[arg(long, short)]
        username: String,
        #[arg(long, short)]
        password: String,
    },
    /// Show the current session.
    Whoami,
    /// Recent tasks.
    Tasks,
    /// Audit log.
    Audit,
    /// Local users (admin).
    User {
        #[command(subcommand)]
        command: UserCommand,
    },
    /// VM lifecycle and disk attach.
    Vm {
        #[command(subcommand)]
        command: VmCommand,
    },
    /// Local volumes (raw / qcow2).
    Vol {
        #[command(subcommand)]
        command: VolCommand,
    },
    /// ISO library.
    Iso {
        #[command(subcommand)]
        command: IsoCommand,
    },
    /// Virtual networks (bridge + IPAM).
    Net {
        #[command(subcommand)]
        command: NetCommand,
    },
    /// Cluster membership and HA.
    Cluster {
        #[command(subcommand)]
        command: ClusterCommand,
    },
    /// Cloud templates (golden images + cloud-init clones).
    Template {
        #[command(subcommand)]
        command: TemplateCommand,
    },
    /// Host apt updates (in-place, does not reflash the node).
    Updates {
        #[command(subcommand)]
        command: UpdatesCommand,
    },
    /// Apt repositories on this node.
    Repo {
        #[command(subcommand)]
        command: RepoCommand,
    },
}

#[derive(Debug, Subcommand)]
enum HostCommand {
    /// ACPI-stop guests, then power off this hypervisor.
    Shutdown,
    /// ACPI-stop guests, then reboot this hypervisor.
    Reboot,
    /// Alias of reboot.
    Restart,
}

#[derive(Debug, Subcommand)]
enum UserCommand {
    List,
    Create {
        #[arg(long, short)]
        username: String,
        #[arg(long, short)]
        password: String,
        #[arg(long, default_value = "operator")]
        role: String,
    },
    /// Update username and/or role (admin).
    Update {
        id: String,
        #[arg(long, short)]
        username: Option<String>,
        #[arg(long)]
        role: Option<String>,
    },
    #[command(name = "rm")]
    Remove {
        id: String,
    },
    /// Change the signed-in user's password.
    Passwd {
        #[arg(long)]
        current: String,
        #[arg(long)]
        new: String,
    },
}

#[derive(Debug, Subcommand)]
enum ClusterCommand {
    Status,
    Join {
        #[arg(long)]
        peer: String,
        #[arg(long, short)]
        username: String,
        #[arg(long, short)]
        password: String,
    },
    Leave,
    /// Arm HA failover after planned maintenance.
    #[command(name = "ha-arm")]
    HaArm,
    /// Disarm HA failover and fencing for planned maintenance.
    #[command(name = "ha-disarm")]
    HaDisarm,
    /// Restart-migrate running guests off this node (or --node).
    Drain {
        #[arg(long)]
        node: Option<String>,
    },
    /// Spread running guests that share a placement group.
    Rebalance,
}

#[derive(Debug, Subcommand)]
enum VmCommand {
    Create {
        /// Numeric VM ID (3-10 digits).
        #[arg(long)]
        id: VmId,
        #[arg(long)]
        name: String,
        #[arg(long, default_value_t = 1)]
        cpus: u8,
        #[arg(long, default_value_t = 512)]
        memory: u32,
        #[arg(long)]
        kernel: Option<PathBuf>,
        #[arg(long)]
        initramfs: Option<PathBuf>,
        #[arg(long)]
        firmware: Option<PathBuf>,
        #[arg(long)]
        cmdline: Option<String>,
        #[arg(long)]
        disk: Vec<PathBuf>,
        /// ISO library name, or a host path to import first.
        #[arg(long)]
        iso: Option<String>,
        /// Create and attach a new boot disk (e.g. 32G). Used with --iso.
        #[arg(long)]
        disk_size: Option<String>,
        /// Attach this network (id or name).
        #[arg(long)]
        net: Option<String>,
        /// Use graphics (VGA) console instead of serial.
        #[arg(long)]
        graphics: bool,
        /// Start the guest after create (ISO/disk attach included).
        #[arg(long)]
        start: bool,
        /// Start this guest when the node boots.
        #[arg(long)]
        autostart: bool,
        /// Seconds to wait after node boot before autostart.
        #[arg(long, default_value_t = 0)]
        autostart_delay: u64,
        /// Relative autostart order (lower first).
        #[arg(long, default_value_t = 0)]
        autostart_order: u32,
        /// Place this guest away from others with the same group name.
        #[arg(long)]
        group: Option<String>,
        /// Operator note stored with the guest.
        #[arg(long)]
        notes: Option<String>,
    },
    Start {
        id: VmId,
    },
    Stop {
        id: VmId,
    },
    /// ACPI shutdown (guest OS powers off when possible).
    Shutdown {
        id: VmId,
    },
    /// Hard reset while running (QEMU) or stop+start (Cloud Hypervisor).
    Restart {
        id: VmId,
    },
    Migrate {
        id: VmId,
        #[arg(long)]
        target: Option<String>,
    },
    #[command(name = "rm")]
    Remove {
        id: VmId,
    },
    List,
    Show {
        id: VmId,
    },
    /// Change name, note, console, vCPU, memory, HA, autostart, or placement group.
    Update {
        id: VmId,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        cpus: Option<u8>,
        #[arg(long)]
        memory: Option<u32>,
        #[arg(long)]
        ha: Option<bool>,
        #[arg(long)]
        autostart: Option<bool>,
        #[arg(long)]
        autostart_delay: Option<u64>,
        #[arg(long)]
        autostart_order: Option<u32>,
        /// Placement group. An empty value clears it.
        #[arg(long)]
        group: Option<String>,
        /// Operator note. An empty value clears it.
        #[arg(long)]
        notes: Option<String>,
        /// serial or graphics. The guest must be stopped.
        #[arg(long, value_parser = clap::value_parser!(ConsoleType))]
        console: Option<ConsoleType>,
    },
    /// Convert a stopped guest into a cloud template.
    Template {
        id: VmId,
    },
    /// Clone a guest or cloud template.
    Clone {
        id: VmId,
        #[arg(long)]
        name: String,
        #[arg(long)]
        new_id: Option<VmId>,
        #[arg(long)]
        linked: bool,
        #[arg(long)]
        cpus: Option<u8>,
        #[arg(long)]
        memory: Option<u32>,
        /// Grow the cloned OS disk, e.g. 40G.
        #[arg(long)]
        disk_size: Option<String>,
        #[arg(long)]
        net: Option<String>,
        #[arg(long)]
        ip: Option<String>,
        /// IPv4 plus IPv6 SLAAC. Default is IPv4 only.
        #[arg(long)]
        dual_stack: bool,
        #[arg(long)]
        user: Option<String>,
        #[arg(long)]
        password: Option<String>,
        #[arg(long)]
        hostname: Option<String>,
        #[arg(long = "ssh-key", value_name = "KEY|FILE")]
        ssh_key: Vec<String>,
        #[arg(long)]
        cloud_init: bool,
        #[arg(long)]
        start: bool,
        /// Placement group for the new guest. An empty value clears a group copied from the source.
        #[arg(long)]
        group: Option<String>,
        /// Operator note for the new guest.
        #[arg(long)]
        notes: Option<String>,
    },
    Disk {
        #[command(subcommand)]
        command: DiskCommand,
    },
    Cdrom {
        #[command(subcommand)]
        command: CdromCommand,
    },
    Nic {
        #[command(subcommand)]
        command: NicCommand,
    },
    /// Snapshot this guest's disks on a schedule, including while it is running.
    Snapshot {
        id: VmId,
        #[command(subcommand)]
        command: SnapshotScheduleCommand,
    },
    /// Export or restore a stopped guest's local disks.
    Backup {
        id: VmId,
        #[command(subcommand)]
        command: BackupCommand,
    },
    /// Serial console. --follow tails the log; --attach is an interactive websocket.
    Console {
        id: VmId,
        #[arg(long)]
        follow: bool,
        #[arg(long)]
        attach: bool,
    },
}

#[derive(Debug, Subcommand)]
enum SnapshotScheduleCommand {
    /// Snapshot every disk on this guest. A running guest is snapshotted in place when the disk allows it.
    Create {
        name: String,
        /// Description stored with the snapshot.
        #[arg(long)]
        notes: Option<String>,
    },
    /// Roll every disk back to this snapshot. The guest must be stopped.
    Rollback { name: String },
    /// Create a new guest from this snapshot. The source guest can stay running.
    Clone {
        /// Snapshot name.
        snapshot: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        new_id: Option<VmId>,
    },
    /// Configure automatic snapshots. A running guest is snapshotted in place when the disk allows it.
    Schedule {
        /// Hours between snapshots.
        #[arg(long, default_value_t = 24)]
        every: u32,
        /// Keep this many newest scheduled snapshots. Zero keeps all. Named snapshots stay.
        #[arg(long, default_value_t = 3)]
        keep: u32,
        /// Disable the job but keep the interval and retention settings.
        #[arg(long)]
        off: bool,
        /// Remove the schedule entirely.
        #[arg(long)]
        clear: bool,
    },
    /// Update the description on an existing snapshot. The guest can stay running.
    Notes {
        name: String,
        /// Description. Pass an empty string to clear.
        #[arg(long)]
        notes: Option<String>,
    },
    /// Remove this snapshot from the guest's disks. The guest can stay running.
    #[command(name = "rm")]
    Remove { name: String },
}

#[derive(Debug, Subcommand)]
enum BackupCommand {
    /// List backups for this guest.
    List,
    /// Export the guest's local disks. The guest must be stopped.
    Create {
        #[arg(long)]
        notes: Option<String>,
    },
    /// Update the description on an existing backup.
    Notes {
        backup: String,
        /// Description. Pass an empty string to clear.
        #[arg(long)]
        notes: Option<String>,
    },
    /// Change the display name of an existing backup (on-disk id stays put).
    Rename {
        backup: String,
        #[arg(long)]
        name: String,
    },
    /// Copy a backup back onto the disks still attached to this guest.
    Restore { backup: String },
    /// Delete a backup.
    #[command(name = "rm")]
    Remove { backup: String },
    /// Configure automatic backups while the guest is stopped.
    Schedule {
        /// Hours between backups.
        #[arg(long, default_value_t = 24)]
        every: u32,
        /// Keep this many newest backups after a scheduled run. Zero keeps all.
        #[arg(long, default_value_t = 3)]
        keep: u32,
        /// Disable the job but keep the interval and retention settings.
        #[arg(long)]
        off: bool,
        /// Remove the schedule entirely.
        #[arg(long)]
        clear: bool,
    },
}

#[derive(Debug, Subcommand)]
enum DiskCommand {
    Attach {
        vm: VmId,
        #[arg(long)]
        volume: VolumeId,
    },
    Detach {
        vm: VmId,
        #[arg(long)]
        volume: VolumeId,
    },
}

#[derive(Debug, Subcommand)]
enum CdromCommand {
    Attach {
        vm: VmId,
        #[arg(long)]
        iso: String,
    },
    Detach {
        vm: VmId,
        #[arg(long)]
        iso: String,
    },
}

#[derive(Debug, Subcommand)]
enum NicCommand {
    Attach {
        vm: VmId,
        #[arg(long)]
        network: NetworkId,
        #[arg(long)]
        ip: Option<String>,
        /// IPv4 plus IPv6 SLAAC. Default is IPv4 only.
        #[arg(long)]
        dual_stack: bool,
    },
    Detach {
        vm: VmId,
        #[arg(long)]
        tap: String,
    },
}

#[derive(Debug, Subcommand)]
enum NetCommand {
    Create {
        #[arg(long)]
        name: String,
        #[arg(long, default_value = "10.88.0.0/24")]
        cidr: String,
        #[arg(long)]
        gateway: Option<String>,
        #[arg(long)]
        bridge: Option<String>,
        #[arg(long, default_value = "nat")]
        mode: String,
        #[arg(long, default_value_t = true)]
        dhcp: bool,
        #[arg(long, default_value_t = true)]
        isolate: bool,
        /// Operator note stored with the network.
        #[arg(long)]
        notes: Option<String>,
    },
    List,
    Show {
        id: NetworkId,
    },
    /// Change the network's display name. Bridge and CIDR stay the same.
    Rename {
        id: NetworkId,
        #[arg(long)]
        name: String,
    },
    /// Set or clear the operator note on a network.
    Update {
        id: NetworkId,
        /// Operator note. Pass an empty string to clear.
        #[arg(long)]
        notes: Option<String>,
    },
    #[command(name = "rm")]
    Remove {
        id: NetworkId,
    },
}

#[derive(Debug, Subcommand)]
enum VolCommand {
    Create {
        #[arg(long)]
        name: String,
        #[arg(long)]
        size: String,
        #[arg(long, default_value = "raw")]
        format: VolumeFormat,
        #[arg(long)]
        replicas: Option<u8>,
        /// replica (local file) or rbd (Ceph). Default is the host setting.
        #[arg(long)]
        backend: Option<pertisk_types::StorageBackend>,
        /// Operator note stored with the volume.
        #[arg(long)]
        notes: Option<String>,
    },
    List,
    Show {
        id: VolumeId,
    },
    #[command(name = "rm")]
    Remove {
        id: VolumeId,
    },
    Resize {
        id: VolumeId,
        #[arg(long)]
        size: String,
    },
    /// Change the volume's display name. Local files stay keyed by volume id.
    Rename {
        id: VolumeId,
        #[arg(long)]
        name: String,
    },
    /// Set or clear the operator note on a volume.
    Update {
        id: VolumeId,
        /// Operator note. Pass an empty string to clear.
        #[arg(long)]
        notes: Option<String>,
    },
    Clone {
        id: VolumeId,
        #[arg(long)]
        name: String,
        #[arg(long)]
        linked: bool,
    },
    Snap {
        id: VolumeId,
        #[arg(long)]
        name: String,
        /// Description stored with the snapshot.
        #[arg(long)]
        notes: Option<String>,
    },
    /// Update the description on an existing volume snapshot.
    #[command(name = "snap-notes")]
    SnapNotes {
        id: VolumeId,
        #[arg(long)]
        snap: String,
        /// Description. Pass an empty string to clear.
        #[arg(long)]
        notes: Option<String>,
    },
    Restore {
        id: VolumeId,
        #[arg(long)]
        snap: String,
    },
    /// Remove one snapshot from a volume.
    #[command(name = "snap-rm")]
    SnapRemove {
        id: VolumeId,
        #[arg(long)]
        snap: String,
    },
}

#[derive(Debug, Subcommand)]
enum TemplateCommand {
    List,
    /// Wrap an existing volume as a cloud template.
    Create {
        #[arg(long)]
        name: String,
        #[arg(long)]
        volume: VolumeId,
        #[arg(long)]
        id: Option<VmId>,
        #[arg(long, default_value_t = 1)]
        cpus: u8,
        #[arg(long, default_value_t = 1024)]
        memory: u32,
        /// Operator note stored with the template.
        #[arg(long)]
        notes: Option<String>,
    },
    /// Upload a cloud disk image (qcow2/raw) and wrap it as a template.
    Import {
        image: PathBuf,
        #[arg(long)]
        name: String,
        #[arg(long)]
        format: Option<VolumeFormat>,
        #[arg(long, default_value_t = 1)]
        cpus: u8,
        #[arg(long, default_value_t = 1024)]
        memory: u32,
        /// Operator note stored with the template.
        #[arg(long)]
        notes: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum UpdatesCommand {
    /// List packages that apt can upgrade.
    List,
    /// apt-get update
    Refresh,
    /// apt-get dist-upgrade (keeps guests and /var/lib/pertisk).
    Upgrade,
}

#[derive(Debug, Subcommand)]
enum RepoCommand {
    List,
    Add {
        #[arg(long)]
        name: String,
        #[arg(long)]
        uri: String,
        #[arg(long)]
        suite: String,
        #[arg(long, default_value = "main")]
        components: String,
    },
    Enable {
        id: String,
    },
    Disable {
        id: String,
    },
}

#[derive(Debug, Subcommand)]
enum IsoCommand {
    Import {
        path: PathBuf,
        #[arg(long)]
        name: Option<String>,
        /// Operator note stored with the ISO.
        #[arg(long)]
        notes: Option<String>,
    },
    /// Cloud-init NoCloud seed ISO (cidata). Attach as CD-ROM next to a cloud disk image.
    CloudInit {
        #[arg(long)]
        name: String,
        #[arg(long)]
        hostname: Option<String>,
        #[arg(long)]
        user: Option<String>,
        #[arg(long)]
        password: Option<String>,
        #[arg(long = "ssh-key", value_name = "KEY|FILE")]
        ssh_key: Vec<String>,
        #[arg(long)]
        userdata: Option<String>,
        /// Operator note stored with the seed ISO.
        #[arg(long)]
        notes: Option<String>,
    },
    List,
    /// Update the operator note on an ISO.
    Update {
        name: String,
        /// Operator note. Pass an empty string to clear.
        #[arg(long)]
        notes: Option<String>,
    },
    #[command(name = "rm")]
    Remove {
        name: String,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(cli.insecure)
        .build()
        .context("http client")?;
    if !matches!(cli.command, Command::Login { .. }) {
        let _ = ensure_local_auth(&client, &cli.url).await;
    }
    match cli.command {
        Command::Host { command } => match command {
            Some(HostCommand::Shutdown) => {
                let result: HostPowerResult =
                    post_empty(&client, &cli.url, "/v1/host/shutdown").await?;
                println!(
                    "shutdown scheduled ({} running guest{})",
                    result.guests,
                    if result.guests == 1 { "" } else { "s" }
                );
            }
            Some(HostCommand::Reboot | HostCommand::Restart) => {
                let result: HostPowerResult =
                    post_empty(&client, &cli.url, "/v1/host/reboot").await?;
                println!(
                    "reboot scheduled ({} running guest{})",
                    result.guests,
                    if result.guests == 1 { "" } else { "s" }
                );
            }
            None => {
                let info: HostInfo = get_json(&client, &cli.url, "/v1/host").await?;
                println!("version            {}", info.version);
                println!("os                 {}", info.os);
                println!("arch               {}", info.arch);
                println!("kvm                {}", info.kvm);
                println!("driver             {}", info.driver);
                println!(
                    "cloud-hypervisor   {}",
                    info.cloud_hypervisor
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "not found".into())
                );
                println!(
                    "firmware           {}",
                    info.firmware
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "not found (kernel boot only)".into())
                );
                println!("listen             {}", info.listen);
                println!(
                    "tls                {}",
                    info.tls_listen.as_deref().unwrap_or("off")
                );
                println!(
                    "ipv4               {}",
                    if info.ipv4.is_empty() {
                        "—".into()
                    } else {
                        info.ipv4.join(", ")
                    }
                );
                println!("ipv6               {}", {
                    let ipv6: Vec<_> = info
                        .ipv6
                        .iter()
                        .filter(|ip| !ip.to_ascii_lowercase().starts_with("fe80:"))
                        .cloned()
                        .collect();
                    if ipv6.is_empty() {
                        "—".into()
                    } else {
                        ipv6.join(", ")
                    }
                });
                println!("data_dir           {}", info.data_dir.display());
                println!("storage            {}", info.storage_root.display());
                println!(
                    "backend            {} replicas={} rbd={} zfs={}",
                    info.storage_backend,
                    info.replica_count,
                    if info.rbd { "available" } else { "not found" },
                    if info.zfs { "available" } else { "not found" }
                );
                println!(
                    "qemu-img           {}",
                    info.qemu_img
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "not found (raw volumes only)".into())
                );
                println!(
                    "host-links         {}",
                    if info.apply_host_links {
                        "linux ip/tap"
                    } else {
                        "inventory only"
                    }
                );
                println!(
                    "node               {}",
                    info.node_id
                        .map(|id| id.to_string())
                        .unwrap_or_else(|| "-".into())
                );
                println!("quorum             {}", info.quorum);
                if let Ok(status) =
                    get_json::<ClusterStatus>(&client, &cli.url, "/v1/cluster").await
                {
                    for member in &status.members {
                        if info.node_id == Some(member.id) {
                            println!(
                                "capacity           vcpu {}/{} mem {}/{} MiB",
                                member.used_vcpus,
                                member.cpus,
                                member.used_memory_mib,
                                member.memory_mib
                            );
                        }
                    }
                }
                if !info.kvm {
                    eprintln!(
                        "note: /dev/kvm is missing; this machine can run the mock driver only"
                    );
                }
            }
        },
        Command::Login { username, password } => {
            let out: TokenResponse = post_json(
                &client,
                &cli.url,
                "/v1/login",
                &LoginRequest { username, password },
            )
            .await?;
            let path = token_path();
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, &out.token)?;
            println!(
                "{} {} (token saved to {})",
                out.username,
                out.role,
                path.display()
            );
        }
        Command::Whoami => {
            let session: serde_json::Value = get_json(&client, &cli.url, "/v1/session").await?;
            println!("{}", serde_json::to_string_pretty(&session)?);
        }
        Command::Tasks => {
            let tasks: Vec<TaskRecord> = get_json(&client, &cli.url, "/v1/tasks").await?;
            if tasks.is_empty() {
                println!("no tasks");
                return Ok(());
            }
            println!("{:<36} {:<14} {:<8} {}", "ID", "KIND", "STATUS", "ACTOR");
            for task in tasks {
                println!(
                    "{:<36} {:<14} {:<8} {}",
                    task.id, task.kind, task.status, task.actor
                );
            }
        }
        Command::Audit => {
            let events: Vec<AuditEvent> = get_json(&client, &cli.url, "/v1/audit").await?;
            if events.is_empty() {
                println!("no audit events");
                return Ok(());
            }
            for event in events {
                println!(
                    "{} {} {}",
                    event.actor,
                    event.action,
                    event.target.unwrap_or_default()
                );
            }
        }
        Command::User { command } => match command {
            UserCommand::List => {
                let users: Vec<UserRecord> = get_json(&client, &cli.url, "/v1/users").await?;
                if users.is_empty() {
                    println!("no users");
                    return Ok(());
                }
                println!("{:<38} {:<16} {}", "ID", "USERNAME", "ROLE");
                for user in users {
                    println!("{:<38} {:<16} {}", user.id, user.username, user.role);
                }
            }
            UserCommand::Create {
                username,
                password,
                role,
            } => {
                let role: Role = role.parse().map_err(|err| anyhow::anyhow!("{err}"))?;
                let user: UserRecord = post_json(
                    &client,
                    &cli.url,
                    "/v1/users",
                    &CreateUserRequest {
                        username,
                        password,
                        role,
                    },
                )
                .await?;
                println!("{} {} {}", user.id, user.username, user.role);
            }
            UserCommand::Update {
                id,
                username,
                role,
            } => {
                if username.is_none() && role.is_none() {
                    bail!("provide --username and/or --role");
                }
                let role = role
                    .map(|value| value.parse::<Role>())
                    .transpose()
                    .map_err(|err| anyhow::anyhow!("{err}"))?;
                let user: UserRecord = patch_json(
                    &client,
                    &cli.url,
                    &format!("/v1/users/{id}"),
                    &UpdateUserRequest { username, role },
                )
                .await?;
                println!("{} {} {}", user.id, user.username, user.role);
            }
            UserCommand::Remove { id } => {
                delete(&client, &cli.url, &format!("/v1/users/{id}")).await?;
            }
            UserCommand::Passwd { current, new } => {
                let _: serde_json::Value = post_json(
                    &client,
                    &cli.url,
                    "/v1/session/password",
                    &ChangePasswordRequest {
                        current_password: current,
                        new_password: new,
                    },
                )
                .await?;
                println!("password updated");
            }
        },
        Command::Cluster { command } => match command {
            ClusterCommand::Status => {
                let status: ClusterStatus = get_json(&client, &cli.url, "/v1/cluster").await?;
                println!(
                    "cluster {} gen {} leader {} quorum {} fenced {} ha {}",
                    status.name,
                    status.generation,
                    status
                        .leader_id
                        .map(|id| id.to_string())
                        .unwrap_or_else(|| "-".into()),
                    status.quorum,
                    status.fenced,
                    if status.ha_armed { "armed" } else { "disarmed" }
                );
                println!(
                    "{:<38} {:<12} {:<8} {:<12} {:<16} {}",
                    "ID", "NAME", "ONLINE", "VCPU", "MEM MiB", "URL"
                );
                for member in status.members {
                    println!(
                        "{:<38} {:<12} {:<8} {:<12} {:<16} {}",
                        member.id,
                        member.name,
                        member.online,
                        format!("{}/{}", member.used_vcpus, member.cpus),
                        format!("{}/{}", member.used_memory_mib, member.memory_mib),
                        member.peer_url
                    );
                    if !member.ipv4.is_empty() || !member.ipv6.is_empty() {
                        let mut addrs = member.ipv4;
                        addrs.extend(
                            member
                                .ipv6
                                .into_iter()
                                .filter(|ip| !ip.to_ascii_lowercase().starts_with("fe80:")),
                        );
                        if !addrs.is_empty() {
                            println!("  {}", addrs.join(", "));
                        }
                    }
                }
            }
            ClusterCommand::Join {
                peer,
                username,
                password,
            } => {
                let status: ClusterStatus = post_json(
                    &client,
                    &cli.url,
                    "/v1/cluster/join",
                    &JoinClusterRequest {
                        peer,
                        username,
                        password,
                    },
                )
                .await?;
                println!(
                    "joined {} ({} nodes, quorum {})",
                    status.name,
                    status.members.len(),
                    status.quorum
                );
            }
            ClusterCommand::Leave => {
                let status: ClusterStatus =
                    post_empty(&client, &cli.url, "/v1/cluster/leave").await?;
                println!("solo {} quorum {}", status.name, status.quorum);
            }
            ClusterCommand::HaArm => {
                let status: ClusterStatus = post_json(
                    &client,
                    &cli.url,
                    "/v1/cluster/ha",
                    &SetHaArmedRequest { armed: true },
                )
                .await?;
                println!("HA armed (failover on)");
                println!(
                    "cluster {} quorum {} fenced {}",
                    status.name, status.quorum, status.fenced
                );
            }
            ClusterCommand::HaDisarm => {
                let status: ClusterStatus = post_json(
                    &client,
                    &cli.url,
                    "/v1/cluster/ha",
                    &SetHaArmedRequest { armed: false },
                )
                .await?;
                println!("HA disarmed (failover off; planned maintenance)");
                println!("cluster {} quorum {}", status.name, status.quorum);
            }
            ClusterCommand::Drain { node } => {
                let target = node
                    .map(|s| s.parse())
                    .transpose()
                    .context("invalid --node")?;
                let result: pertisk_types::DrainResponse = post_json(
                    &client,
                    &cli.url,
                    "/v1/cluster/drain",
                    &DrainRequest { node: target },
                )
                .await?;
                println!(
                    "drained {} ({} guests moved; QEMU guests live-migrate, ZFS stays)",
                    result.node_id,
                    result.moved.len()
                );
                for vm in result.moved {
                    print_vm(&vm);
                }
            }
            ClusterCommand::Rebalance => {
                let result: pertisk_types::RebalanceResponse = post_json(
                    &client,
                    &cli.url,
                    "/v1/cluster/rebalance",
                    &serde_json::json!({}),
                )
                .await?;
                println!(
                    "rebalanced ({} guests moved, {} skipped)",
                    result.moved.len(),
                    result.skipped.len()
                );
                for vm in result.moved {
                    print_vm(&vm);
                }
                for note in result.skipped {
                    println!("skipped {note}");
                }
            }
        },
        Command::Template { command } => match command {
            TemplateCommand::List => {
                let vms: Vec<VmRecord> = get_json(&client, &cli.url, "/v1/templates").await?;
                if vms.is_empty() {
                    println!("no templates");
                    return Ok(());
                }
                println!(
                    "{:<38} {:<16} {:>4} {:>8} {:>6}  {}",
                    "ID", "NAME", "CPU", "MEM", "DISKS", "NOTES"
                );
                for vm in vms {
                    println!(
                        "{:<38} {:<16} {:>4} {:>8} {:>6}  {}",
                        vm.id,
                        vm.spec.name,
                        vm.spec.vcpus,
                        vm.spec.memory_mib,
                        vm.spec.disks.len(),
                        vm.spec.notes.as_deref().unwrap_or("")
                    );
                }
            }
            TemplateCommand::Create {
                name,
                volume,
                id,
                cpus,
                memory,
                notes,
            } => {
                let record: VmRecord = post_json(
                    &client,
                    &cli.url,
                    "/v1/templates",
                    &CreateTemplateRequest {
                        id,
                        name,
                        volume_id: volume,
                        vcpus: Some(cpus),
                        memory_mib: Some(memory),
                        console_type: None,
                        notes,
                    },
                )
                .await?;
                print_vm(&record);
            }
            TemplateCommand::Import {
                image,
                name,
                format,
                cpus,
                memory,
                notes,
            } => {
                let format = format.unwrap_or_else(|| {
                    match image
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .as_str()
                    {
                        "qcow2" | "img" => VolumeFormat::Qcow2,
                        _ => VolumeFormat::Raw,
                    }
                });
                let bytes = tokio::fs::read(&image).await?;
                let mut url = format!(
                    "{}/v1/templates/import?name={}&format={}&vcpus={cpus}&memory_mib={memory}",
                    cli.url.trim_end_matches('/'),
                    urlencoding_name(&name),
                    format.as_str()
                );
                if let Some(notes) = notes.as_deref() {
                    url.push_str(&format!("&notes={}", urlencoding_name(notes)));
                }
                let response = with_auth(client.post(url))
                    .header("content-type", "application/octet-stream")
                    .body(bytes)
                    .send()
                    .await?;
                let record: VmRecord = read_json(response).await?;
                print_vm(&record);
            }
        },
        Command::Updates { command } => match command {
            UpdatesCommand::List => {
                let status: UpdatesStatus = get_json(&client, &cli.url, "/v1/updates").await?;
                if !status.apt {
                    println!(
                        "{}",
                        status.reason.unwrap_or_else(|| "apt not available".into())
                    );
                    return Ok(());
                }
                if status.reboot_required {
                    println!("reboot required");
                }
                if status.packages.is_empty() {
                    println!("already up to date");
                    return Ok(());
                }
                println!(
                    "{:<28} {:<22} {:<22} {}",
                    "PACKAGE", "VERSION", "AVAILABLE", "ORIGIN"
                );
                for pkg in status.packages {
                    println!(
                        "{:<28} {:<22} {:<22} {}",
                        pkg.name, pkg.version, pkg.available, pkg.origin
                    );
                }
            }
            UpdatesCommand::Refresh => {
                let result: AptActionResult =
                    post_empty(&client, &cli.url, "/v1/updates/refresh").await?;
                print!("{}", result.log);
                if !result.log.ends_with('\n') {
                    println!();
                }
            }
            UpdatesCommand::Upgrade => {
                let result: AptActionResult =
                    post_empty(&client, &cli.url, "/v1/updates/upgrade").await?;
                print!("{}", result.log);
                if !result.log.ends_with('\n') {
                    println!();
                }
                if result.reboot_required {
                    println!("reboot required (kernel or firmware changed)");
                }
            }
        },
        Command::Repo { command } => match command {
            RepoCommand::List => {
                let repos: Vec<AptRepository> =
                    get_json(&client, &cli.url, "/v1/repositories").await?;
                if repos.is_empty() {
                    println!("no repositories");
                    return Ok(());
                }
                println!(
                    "{:<8} {:<8} {:<40} {:<18} {}",
                    "ON", "TYPE", "URI", "SUITE", "COMPONENTS"
                );
                for repo in repos {
                    println!(
                        "{:<8} {:<8} {:<40} {:<18} {}",
                        if repo.enabled { "yes" } else { "no" },
                        repo.types,
                        repo.uri,
                        repo.suite,
                        repo.components
                    );
                    println!("         {}", repo.id);
                }
            }
            RepoCommand::Add {
                name,
                uri,
                suite,
                components,
            } => {
                let repo: AptRepository = post_json(
                    &client,
                    &cli.url,
                    "/v1/repositories",
                    &AddRepositoryRequest {
                        name,
                        uri,
                        suite,
                        components,
                    },
                )
                .await?;
                println!("{} {}", repo.id, repo.uri);
            }
            RepoCommand::Enable { id } => {
                let repo: AptRepository = patch_json(
                    &client,
                    &cli.url,
                    "/v1/repositories",
                    &SetRepositoryRequest { id, enabled: true },
                )
                .await?;
                println!("enabled {}", repo.id);
            }
            RepoCommand::Disable { id } => {
                let repo: AptRepository = patch_json(
                    &client,
                    &cli.url,
                    "/v1/repositories",
                    &SetRepositoryRequest { id, enabled: false },
                )
                .await?;
                println!("disabled {}", repo.id);
            }
        },
        Command::Vm { command } => match command {
            VmCommand::Create {
                id,
                name,
                cpus,
                memory,
                kernel,
                initramfs,
                firmware,
                cmdline,
                disk,
                iso,
                disk_size,
                net,
                graphics,
                start,
                autostart,
                autostart_delay,
                autostart_order,
                group,
                notes,
            } => {
                let host: HostInfo = get_json(&client, &cli.url, "/v1/host").await?;
                let firmware = firmware.or(host.firmware.clone());
                if iso.is_some() && kernel.is_none() && firmware.is_none() {
                    bail!(
                        "ISO boot needs firmware (hypervisor-fw). Install it or pass --firmware. See scripts/linux-host.sh"
                    );
                }
                let iso_name = if let Some(iso) = iso.as_ref() {
                    Some(ensure_iso(&client, &cli.url, iso).await?)
                } else {
                    None
                };
                let spec = VmSpec {
                    name: name.clone(),
                    vcpus: cpus,
                    memory_mib: memory,
                    kernel,
                    cmdline,
                    initramfs,
                    firmware,
                    disks: disk
                        .into_iter()
                        .map(|path| DiskSpec {
                            path,
                            readonly: false,
                            cdrom: false,
                            volume_id: None,
                            iso_name: None,
                        })
                        .collect(),
                    nets: vec![],
                    serial_log: None,
                    console_type: if graphics {
                        pertisk_types::ConsoleType::Graphics
                    } else {
                        pertisk_types::ConsoleType::Serial
                    },
                    ha: true,
                    autostart,
                    autostart_delay,
                    autostart_order,
                    ssh_user: None,
                    group: group.filter(|name| !name.trim().is_empty()),
                    backup: None,
                    snapshot: None,
                    notes,
                };
                let mut record: VmRecord = post_json(
                    &client,
                    &cli.url,
                    "/v1/vms",
                    &CreateVmRequest { id: Some(id), spec },
                )
                .await?;
                if let Some(size) = disk_size {
                    let vol: VolumeRecord = post_json(
                        &client,
                        &cli.url,
                        "/v1/volumes",
                        &CreateVolumeRequest {
                            name: format!("{name}-disk"),
                            size_bytes: parse_size(&size)?,
                            format: VolumeFormat::Raw,
                            replicas: None,
                            backend: None,
                            notes: None,
                        },
                    )
                    .await?;
                    record = post_json(
                        &client,
                        &cli.url,
                        &format!("/v1/vms/{}/disks", record.id),
                        &AttachDiskRequest { volume_id: vol.id },
                    )
                    .await?;
                }
                if let Some(iso_name) = iso_name {
                    record = post_json(
                        &client,
                        &cli.url,
                        &format!("/v1/vms/{}/cdrom", record.id),
                        &AttachIsoRequest { iso: iso_name },
                    )
                    .await?;
                }
                if let Some(net) = net {
                    let net_id = resolve_network(&client, &cli.url, &net).await?;
                    record = post_json(
                        &client,
                        &cli.url,
                        &format!("/v1/vms/{}/nics", record.id),
                        &AttachNicRequest {
                            network_id: net_id,
                            ip: None,
                            dual_stack: false,
                        },
                    )
                    .await?;
                }
                if start {
                    record = post_empty(&client, &cli.url, &format!("/v1/vms/{}/start", record.id))
                        .await?;
                }
                print_vm(&record);
            }
            VmCommand::Start { id } => {
                let record: VmRecord =
                    post_empty(&client, &cli.url, &format!("/v1/vms/{id}/start")).await?;
                print_vm(&record);
            }
            VmCommand::Stop { id } => {
                let record: VmRecord =
                    post_empty(&client, &cli.url, &format!("/v1/vms/{id}/stop")).await?;
                print_vm(&record);
            }
            VmCommand::Shutdown { id } => {
                let record: VmRecord =
                    post_empty(&client, &cli.url, &format!("/v1/vms/{id}/shutdown")).await?;
                print_vm(&record);
            }
            VmCommand::Restart { id } => {
                let record: VmRecord =
                    post_empty(&client, &cli.url, &format!("/v1/vms/{id}/restart")).await?;
                print_vm(&record);
            }
            VmCommand::Migrate { id, target } => {
                let record: VmRecord = post_json(
                    &client,
                    &cli.url,
                    &format!("/v1/vms/{id}/migrate"),
                    &MigrateRequest {
                        target: target.map(|s| s.parse()).transpose()?,
                    },
                )
                .await?;
                print_vm(&record);
            }
            VmCommand::Remove { id } => {
                delete(&client, &cli.url, &format!("/v1/vms/{id}")).await?;
            }
            VmCommand::List => {
                let vms: Vec<VmRecord> = get_json(&client, &cli.url, "/v1/vms").await?;
                if vms.is_empty() {
                    println!("no vms");
                    return Ok(());
                }
                println!(
                    "{:<38} {:<16} {:<10} {:>4} {:>8} {:>6} {:>4}",
                    "ID", "NAME", "STATE", "CPU", "MEM", "DISKS", "NIC"
                );
                for vm in vms {
                    println!(
                        "{:<38} {:<16} {:<10} {:>4} {:>8} {:>6} {:>4}",
                        vm.id,
                        vm.spec.name,
                        if vm.template {
                            "template".to_string()
                        } else {
                            vm.state.to_string()
                        },
                        vm.spec.vcpus,
                        vm.spec.memory_mib,
                        vm.spec.disks.len(),
                        vm.spec.nets.len()
                    );
                }
            }
            VmCommand::Show { id } => {
                let record: VmRecord =
                    get_json(&client, &cli.url, &format!("/v1/vms/{id}")).await?;
                println!("{}", serde_json::to_string_pretty(&record)?);
            }
            VmCommand::Update {
                id,
                name,
                cpus,
                memory,
                ha,
                autostart,
                autostart_delay,
                autostart_order,
                group,
                notes,
                console,
            } => {
                let record: VmRecord = patch_json(
                    &client,
                    &cli.url,
                    &format!("/v1/vms/{id}"),
                    &UpdateVmRequest {
                        name,
                        vcpus: cpus,
                        memory_mib: memory,
                        ha,
                        autostart,
                        autostart_delay,
                        autostart_order,
                        group,
                        notes,
                        console_type: console,
                    },
                )
                .await?;
                print_vm(&record);
            }
            VmCommand::Template { id } => {
                let record: VmRecord =
                    post_empty(&client, &cli.url, &format!("/v1/vms/{id}/template")).await?;
                print_vm(&record);
            }
            VmCommand::Clone {
                id,
                name,
                new_id,
                linked,
                cpus,
                memory,
                disk_size,
                net,
                ip,
                dual_stack,
                user,
                password,
                hostname,
                ssh_key,
                cloud_init,
                start,
                group,
                notes,
            } => {
                let network_id = if let Some(net) = net {
                    Some(resolve_network(&client, &cli.url, &net).await?)
                } else {
                    None
                };
                let cloud_init = if cloud_init
                    || user.is_some()
                    || password.is_some()
                    || hostname.is_some()
                    || !ssh_key.is_empty()
                {
                    Some(CloudInitConfig {
                        hostname: hostname.or(Some(name.clone())),
                        user,
                        password,
                        ssh_authorized_keys: resolve_ssh_keys(ssh_key)?,
                        userdata: None,
                    })
                } else {
                    None
                };
                let record: VmRecord = post_json(
                    &client,
                    &cli.url,
                    &format!("/v1/vms/{id}/clone"),
                    &CloneVmRequest {
                        id: new_id,
                        name,
                        linked,
                        vcpus: cpus,
                        memory_mib: memory,
                        ha: None,
                        autostart: None,
                        autostart_delay: None,
                        autostart_order: None,
                        group,
                        notes,
                        network_id,
                        ip,
                        dual_stack,
                        cloud_init,
                        disk_size_bytes: disk_size.as_deref().map(parse_size).transpose()?,
                        start,
                    },
                )
                .await?;
                print_vm(&record);
            }
            VmCommand::Disk { command } => match command {
                DiskCommand::Attach { vm, volume } => {
                    let record: VmRecord = post_json(
                        &client,
                        &cli.url,
                        &format!("/v1/vms/{vm}/disks"),
                        &AttachDiskRequest { volume_id: volume },
                    )
                    .await?;
                    print_vm(&record);
                }
                DiskCommand::Detach { vm, volume } => {
                    let record: VmRecord =
                        delete_json(&client, &cli.url, &format!("/v1/vms/{vm}/disks/{volume}"))
                            .await?;
                    print_vm(&record);
                }
            },
            VmCommand::Cdrom { command } => match command {
                CdromCommand::Attach { vm, iso } => {
                    let record: VmRecord = post_json(
                        &client,
                        &cli.url,
                        &format!("/v1/vms/{vm}/cdrom"),
                        &AttachIsoRequest { iso },
                    )
                    .await?;
                    print_vm(&record);
                }
                CdromCommand::Detach { vm, iso } => {
                    let record: VmRecord =
                        delete_json(&client, &cli.url, &format!("/v1/vms/{vm}/cdrom/{iso}"))
                            .await?;
                    print_vm(&record);
                }
            },
            VmCommand::Snapshot { id, command } => match command {
                SnapshotScheduleCommand::Create { name, notes } => {
                    let records: Vec<VolumeRecord> = post_json(
                        &client,
                        &cli.url,
                        &format!("/v1/vms/{id}/snapshots"),
                        &CreateVmSnapshotRequest {
                            name: name.clone(),
                            notes,
                        },
                    )
                    .await?;
                    println!("snapshot {name} on {id} ({} disk(s))", records.len());
                }
                SnapshotScheduleCommand::Clone {
                    snapshot,
                    name,
                    new_id,
                } => {
                    let record: VmRecord = post_json(
                        &client,
                        &cli.url,
                        &format!("/v1/vms/{id}/snapshots/{snapshot}/clone"),
                        &CloneVmSnapshotRequest { id: new_id, name },
                    )
                    .await?;
                    println!(
                        "cloned {id} snapshot {snapshot} to {} ({})",
                        record.id, record.spec.name
                    );
                }
                SnapshotScheduleCommand::Rollback { name } => {
                    let record: VmRecord = post_empty(
                        &client,
                        &cli.url,
                        &format!("/v1/vms/{id}/snapshots/{name}/restore"),
                    )
                    .await?;
                    println!("rolled {} back to {name}", record.id);
                }
                SnapshotScheduleCommand::Schedule {
                    every,
                    keep,
                    off,
                    clear,
                } => {
                    if clear {
                        let record: VmRecord = delete_json(
                            &client,
                            &cli.url,
                            &format!("/v1/vms/{id}/snapshot-schedule"),
                        )
                        .await?;
                        println!("cleared snapshot schedule on {}", record.id);
                    } else {
                        let record: VmRecord = put_json(
                            &client,
                            &cli.url,
                            &format!("/v1/vms/{id}/snapshot-schedule"),
                            &SetSnapshotScheduleRequest {
                                enabled: !off,
                                interval_hours: every,
                                keep,
                            },
                        )
                        .await?;
                        if let Some(sched) = &record.spec.snapshot {
                            println!(
                                "snapshot schedule {} every {}h keep {}",
                                if sched.enabled { "on" } else { "off" },
                                sched.interval_hours,
                                sched.keep
                            );
                        }
                    }
                }
                SnapshotScheduleCommand::Notes { name, notes } => {
                    let Some(notes) = notes else {
                        bail!("pass --notes … (empty string clears the note)");
                    };
                    let _: Vec<VolumeRecord> = patch_json(
                        &client,
                        &cli.url,
                        &format!("/v1/vms/{id}/snapshots/{name}"),
                        &UpdateSnapshotRequest { notes: Some(notes) },
                    )
                    .await?;
                    println!("updated snapshot {name} on {id}");
                }
                SnapshotScheduleCommand::Remove { name } => {
                    delete(&client, &cli.url, &format!("/v1/vms/{id}/snapshots/{name}")).await?;
                    println!("removed snapshot {name} from {id}");
                }
            },
            VmCommand::Backup { id, command } => match command {
                BackupCommand::List => {
                    let list: Vec<VmBackupRecord> =
                        get_json(&client, &cli.url, &format!("/v1/vms/{id}/backups")).await?;
                    if list.is_empty() {
                        println!("no backups");
                    }
                    for backup in list {
                        print!(
                            "{}\t{}\t{}\t{} disk(s)",
                            backup.id,
                            backup.name,
                            format_size(backup.size_bytes),
                            backup.disks.len()
                        );
                        if let Some(notes) =
                            backup.notes.as_deref().filter(|notes| !notes.is_empty())
                        {
                            print!("\t{notes}");
                        }
                        println!();
                    }
                }
                BackupCommand::Create { notes } => {
                    let record: VmBackupRecord = post_json(
                        &client,
                        &cli.url,
                        &format!("/v1/vms/{id}/backups"),
                        &CreateVmBackupRequest { notes },
                    )
                    .await?;
                    println!("created {}", record.id);
                }
                BackupCommand::Notes { backup, notes } => {
                    let Some(notes) = notes else {
                        bail!("pass --notes … (empty string clears the note)");
                    };
                    let record: VmBackupRecord = patch_json(
                        &client,
                        &cli.url,
                        &format!("/v1/vms/{id}/backups/{backup}"),
                        &UpdateVmBackupRequest {
                            name: None,
                            notes: Some(notes),
                        },
                    )
                    .await?;
                    println!("updated {}", record.id);
                }
                BackupCommand::Rename { backup, name } => {
                    let record: VmBackupRecord = patch_json(
                        &client,
                        &cli.url,
                        &format!("/v1/vms/{id}/backups/{backup}"),
                        &UpdateVmBackupRequest {
                            name: Some(name),
                            notes: None,
                        },
                    )
                    .await?;
                    println!("renamed {} -> {}", record.id, record.name);
                }
                BackupCommand::Restore { backup } => {
                    let record: VmBackupRecord = post_empty(
                        &client,
                        &cli.url,
                        &format!("/v1/vms/{id}/backups/{backup}/restore"),
                    )
                    .await?;
                    println!("restored {}", record.id);
                }
                BackupCommand::Remove { backup } => {
                    delete(&client, &cli.url, &format!("/v1/vms/{id}/backups/{backup}")).await?;
                    println!("deleted {backup}");
                }
                BackupCommand::Schedule {
                    every,
                    keep,
                    off,
                    clear,
                } => {
                    if clear {
                        let record: VmRecord = delete_json(
                            &client,
                            &cli.url,
                            &format!("/v1/vms/{id}/backup-schedule"),
                        )
                        .await?;
                        println!("cleared backup schedule on {}", record.id);
                    } else {
                        let record: VmRecord = put_json(
                            &client,
                            &cli.url,
                            &format!("/v1/vms/{id}/backup-schedule"),
                            &SetBackupScheduleRequest {
                                enabled: !off,
                                interval_hours: every,
                                keep,
                            },
                        )
                        .await?;
                        if let Some(sched) = &record.spec.backup {
                            println!(
                                "schedule {} every {}h keep {}",
                                if sched.enabled { "on" } else { "off" },
                                sched.interval_hours,
                                sched.keep
                            );
                        }
                    }
                }
            },
            VmCommand::Nic { command } => match command {
                NicCommand::Attach {
                    vm,
                    network,
                    ip,
                    dual_stack,
                } => {
                    let record: VmRecord = post_json(
                        &client,
                        &cli.url,
                        &format!("/v1/vms/{vm}/nics"),
                        &AttachNicRequest {
                            network_id: network,
                            ip,
                            dual_stack,
                        },
                    )
                    .await?;
                    print_vm(&record);
                }
                NicCommand::Detach { vm, tap } => {
                    let record: VmRecord =
                        delete_json(&client, &cli.url, &format!("/v1/vms/{vm}/nics/{tap}")).await?;
                    print_vm(&record);
                }
            },
            VmCommand::Console { id, follow, attach } => {
                if attach {
                    attach_console(&cli.url, id).await?;
                    return Ok(());
                }
                let mut from = 0u64;
                loop {
                    let chunk: SerialChunk = get_json(
                        &client,
                        &cli.url,
                        &format!("/v1/vms/{id}/console/serial?from={from}&max=8192"),
                    )
                    .await?;
                    if !chunk.text.is_empty() {
                        print!("{}", chunk.text);
                    }
                    from = chunk.next;
                    if !follow {
                        if from == 0 {
                            let info: ConsoleInfo =
                                get_json(&client, &cli.url, &format!("/v1/vms/{id}/console"))
                                    .await?;
                            if info.size == 0 {
                                println!("(empty serial log)");
                            }
                        }
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                }
            }
        },
        Command::Vol { command } => match command {
            VolCommand::Create {
                name,
                size,
                format,
                replicas,
                backend,
                notes,
            } => {
                let req = CreateVolumeRequest {
                    name,
                    size_bytes: parse_size(&size)?,
                    format,
                    replicas,
                    backend,
                    notes,
                };
                let vol: VolumeRecord = post_json(&client, &cli.url, "/v1/volumes", &req).await?;
                print_vol(&vol);
            }
            VolCommand::List => {
                let vols: Vec<VolumeRecord> = get_json(&client, &cli.url, "/v1/volumes").await?;
                if vols.is_empty() {
                    println!("no volumes");
                    return Ok(());
                }
                println!(
                    "{:<38} {:<16} {:<6} {:>8} {:>8} {:>8}",
                    "ID", "NAME", "FMT", "SIZE", "SNAPS", "REPL"
                );
                for vol in vols {
                    println!(
                        "{:<38} {:<16} {:<6} {:>8} {:>8} {:>8}",
                        vol.id,
                        vol.name,
                        vol.format,
                        format_size(vol.size_bytes),
                        vol.snapshots.len(),
                        vol.replicas
                            .len()
                            .max(usize::from(vol.replica_count.max(1)))
                    );
                }
            }
            VolCommand::Show { id } => {
                let vol: VolumeRecord =
                    get_json(&client, &cli.url, &format!("/v1/volumes/{id}")).await?;
                println!("{}", serde_json::to_string_pretty(&vol)?);
            }
            VolCommand::Remove { id } => {
                delete(&client, &cli.url, &format!("/v1/volumes/{id}")).await?;
            }
            VolCommand::Resize { id, size } => {
                let vol: VolumeRecord = post_json(
                    &client,
                    &cli.url,
                    &format!("/v1/volumes/{id}/resize"),
                    &ResizeVolumeRequest {
                        size_bytes: parse_size(&size)?,
                    },
                )
                .await?;
                print_vol(&vol);
            }
            VolCommand::Rename { id, name } => {
                let vol: VolumeRecord = post_json(
                    &client,
                    &cli.url,
                    &format!("/v1/volumes/{id}/rename"),
                    &RenameVolumeRequest { name },
                )
                .await?;
                print_vol(&vol);
            }
            VolCommand::Update { id, notes } => {
                let Some(notes) = notes else {
                    bail!("pass --notes … (empty string clears the note)");
                };
                let vol: VolumeRecord = patch_json(
                    &client,
                    &cli.url,
                    &format!("/v1/volumes/{id}"),
                    &UpdateVolumeRequest { notes: Some(notes) },
                )
                .await?;
                print_vol(&vol);
            }
            VolCommand::Clone { id, name, linked } => {
                let vol: VolumeRecord = post_json(
                    &client,
                    &cli.url,
                    &format!("/v1/volumes/{id}/clone"),
                    &CloneVolumeRequest { name, linked },
                )
                .await?;
                print_vol(&vol);
            }
            VolCommand::Snap { id, name, notes } => {
                let vol: VolumeRecord = post_json(
                    &client,
                    &cli.url,
                    &format!("/v1/volumes/{id}/snapshots"),
                    &SnapshotRequest { name, notes },
                )
                .await?;
                print_vol(&vol);
            }
            VolCommand::SnapNotes { id, snap, notes } => {
                let Some(notes) = notes else {
                    bail!("pass --notes … (empty string clears the note)");
                };
                let vol: VolumeRecord = patch_json(
                    &client,
                    &cli.url,
                    &format!("/v1/volumes/{id}/snapshots/{snap}"),
                    &UpdateSnapshotRequest { notes: Some(notes) },
                )
                .await?;
                print_vol(&vol);
            }
            VolCommand::Restore { id, snap } => {
                let vol: VolumeRecord = post_empty(
                    &client,
                    &cli.url,
                    &format!("/v1/volumes/{id}/snapshots/{snap}/restore"),
                )
                .await?;
                print_vol(&vol);
            }
            VolCommand::SnapRemove { id, snap } => {
                let vol: VolumeRecord = delete_json(
                    &client,
                    &cli.url,
                    &format!("/v1/volumes/{id}/snapshots/{snap}"),
                )
                .await?;
                print_vol(&vol);
            }
        },
        Command::Iso { command } => match command {
            IsoCommand::Import { path, name, notes } => {
                let iso: IsoRecord = post_json(
                    &client,
                    &cli.url,
                    "/v1/isos",
                    &ImportIsoRequest { path, name, notes },
                )
                .await?;
                println!("{} {}", iso.name, format_size(iso.size_bytes));
            }
            IsoCommand::CloudInit {
                name,
                hostname,
                user,
                password,
                ssh_key,
                userdata,
                notes,
            } => {
                let iso: IsoRecord = post_json(
                    &client,
                    &cli.url,
                    "/v1/isos/cloud-init",
                    &CloudInitIsoRequest {
                        name,
                        hostname,
                        user,
                        password,
                        ssh_authorized_keys: resolve_ssh_keys(ssh_key)?,
                        userdata,
                        network: None,
                        notes,
                    },
                )
                .await?;
                println!("{} {}", iso.name, format_size(iso.size_bytes));
            }
            IsoCommand::List => {
                let isos: Vec<IsoRecord> = get_json(&client, &cli.url, "/v1/isos").await?;
                if isos.is_empty() {
                    println!("no isos");
                    return Ok(());
                }
                println!("{:<24} {:>8}  {}", "NAME", "SIZE", "NOTES");
                for iso in isos {
                    println!(
                        "{:<24} {:>8}  {}",
                        iso.name,
                        format_size(iso.size_bytes),
                        iso.notes.as_deref().unwrap_or("")
                    );
                }
            }
            IsoCommand::Update { name, notes } => {
                let Some(notes) = notes else {
                    bail!("pass --notes … (empty string clears the note)");
                };
                let iso: IsoRecord = patch_json(
                    &client,
                    &cli.url,
                    &format!("/v1/isos/{name}"),
                    &UpdateIsoRequest { notes: Some(notes) },
                )
                .await?;
                println!("{} {}", iso.name, format_size(iso.size_bytes));
            }
            IsoCommand::Remove { name } => {
                delete(&client, &cli.url, &format!("/v1/isos/{name}")).await?;
            }
        },
        Command::Net { command } => match command {
            NetCommand::Create {
                name,
                cidr,
                gateway,
                bridge,
                mode,
                dhcp,
                isolate,
                notes,
            } => {
                let mode = match mode.as_str() {
                    "bridge" => pertisk_types::NetworkMode::Bridge,
                    "nat" => pertisk_types::NetworkMode::Nat,
                    other => bail!("unknown network mode '{other}' (nat | bridge)"),
                };
                if mode == pertisk_types::NetworkMode::Bridge && bridge.is_none() {
                    bail!("--mode bridge requires --bridge NAME (created on the host if missing)");
                }
                let net: NetworkRecord = post_json(
                    &client,
                    &cli.url,
                    "/v1/networks",
                    &CreateNetworkRequest {
                        name,
                        cidr,
                        gateway,
                        bridge,
                        dhcp: if mode == pertisk_types::NetworkMode::Bridge {
                            false
                        } else {
                            dhcp
                        },
                        isolate: if mode == pertisk_types::NetworkMode::Bridge {
                            false
                        } else {
                            isolate
                        },
                        mode,
                        notes,
                    },
                )
                .await?;
                print_net(&net);
            }
            NetCommand::List => {
                let nets: Vec<NetworkRecord> = get_json(&client, &cli.url, "/v1/networks").await?;
                if nets.is_empty() {
                    println!("no networks");
                    return Ok(());
                }
                println!(
                    "{:<38} {:<12} {:<8} {:<8} {:<18} {}",
                    "ID", "NAME", "MODE", "BRIDGE", "CIDR", "DHCP"
                );
                for net in nets {
                    print!(
                        "{:<38} {:<12} {:<8} {:<8} {:<18} {}",
                        net.id, net.name, net.mode, net.bridge, net.cidr, net.dhcp
                    );
                    if let Some(notes) = net.notes.as_deref().filter(|n| !n.is_empty()) {
                        print!("\t{notes}");
                    }
                    println!();
                }
            }
            NetCommand::Show { id } => {
                let net: NetworkRecord =
                    get_json(&client, &cli.url, &format!("/v1/networks/{id}")).await?;
                println!("{}", serde_json::to_string_pretty(&net)?);
            }
            NetCommand::Rename { id, name } => {
                let net: NetworkRecord = post_json(
                    &client,
                    &cli.url,
                    &format!("/v1/networks/{id}/rename"),
                    &RenameNetworkRequest { name },
                )
                .await?;
                print_net(&net);
            }
            NetCommand::Update { id, notes } => {
                let Some(notes) = notes else {
                    bail!("pass --notes … (empty string clears the note)");
                };
                let net: NetworkRecord = patch_json(
                    &client,
                    &cli.url,
                    &format!("/v1/networks/{id}"),
                    &UpdateNetworkRequest { notes: Some(notes) },
                )
                .await?;
                print_net(&net);
            }
            NetCommand::Remove { id } => {
                delete(&client, &cli.url, &format!("/v1/networks/{id}")).await?;
            }
        },
    }
    Ok(())
}

fn print_vm(record: &VmRecord) {
    println!(
        "{} {} {} {}",
        record.id,
        record.spec.name,
        if record.template {
            "template".to_string()
        } else {
            record.state.to_string()
        },
        record
            .node_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "-".into())
    );
    if let Some(notes) = record
        .spec
        .notes
        .as_deref()
        .filter(|notes| !notes.is_empty())
    {
        println!("{notes}");
    }
}

fn urlencoding_name(name: &str) -> String {
    let mut out = String::new();
    for byte in name.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn looks_like_ssh_key(line: &str) -> bool {
    let line = line.trim();
    !line.is_empty()
        && !line.starts_with('#')
        && (line.starts_with("ssh-")
            || line.starts_with("ecdsa-")
            || line.starts_with("sk-ssh-")
            || line.starts_with("sk-ecdsa-"))
}

/// Accept a public-key line or a path to a `.pub` / authorized_keys file.
fn resolve_ssh_keys(items: Vec<String>) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for item in items {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        let expanded = if trimmed.starts_with("~/") {
            match std::env::var("HOME") {
                Ok(home) => format!("{home}/{}", trimmed.trim_start_matches("~/")),
                Err(_) => trimmed.to_string(),
            }
        } else {
            trimmed.to_string()
        };
        let path = PathBuf::from(&expanded);
        if path.is_file() {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("read ssh key {}", path.display()))?;
            for line in text.lines() {
                let line = line.trim();
                if looks_like_ssh_key(line) && !out.iter().any(|k: &String| k == line) {
                    out.push(line.to_string());
                }
            }
            continue;
        }
        if looks_like_ssh_key(trimmed) {
            if !out.iter().any(|k: &String| k == trimmed) {
                out.push(trimmed.to_string());
            }
            continue;
        }
        bail!("ssh key is neither a public-key string nor a readable file: {trimmed}");
    }
    Ok(out)
}

fn print_net(record: &NetworkRecord) {
    println!(
        "{} {} {} {} {}",
        record.id, record.name, record.mode, record.bridge, record.cidr
    );
    if let Some(notes) = record.notes.as_deref().filter(|notes| !notes.is_empty()) {
        println!("{notes}");
    }
}

fn print_vol(record: &VolumeRecord) {
    println!(
        "{} {} {} {} backend={} replicas={}",
        record.id,
        record.name,
        record.format,
        format_size(record.size_bytes),
        record.backend,
        record.replicas.len()
    );
    if let Some(notes) = record.notes.as_deref().filter(|notes| !notes.is_empty()) {
        println!("{notes}");
    }
}

fn token_path() -> PathBuf {
    if let Ok(path) = std::env::var("PERTISK_TOKEN_FILE") {
        return PathBuf::from(path);
    }
    default_home().join("token")
}

fn load_token() -> Option<String> {
    std::env::var("PERTISK_TOKEN")
        .ok()
        .or_else(|| std::fs::read_to_string(token_path()).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn is_loopback_url(url: &str) -> bool {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let hostport = rest.split('/').next().unwrap_or(rest);
    let host = if let Some(rest) = hostport.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        hostport.split(':').next().unwrap_or(hostport)
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

fn local_admin_password() -> Option<String> {
    if let Ok(pass) = std::env::var("PERTISK_ADMIN_PASSWORD") {
        let pass = pass.trim().to_string();
        if !pass.is_empty() {
            return Some(pass);
        }
    }
    for path in ["/etc/pertisk/admin", "/etc/pertisk/admin.pass"] {
        if let Ok(pass) = std::fs::read_to_string(path) {
            let pass = pass.trim().to_string();
            if !pass.is_empty() {
                return Some(pass);
            }
        }
    }
    None
}

/// On the node itself, root can use /etc/pertisk/admin instead of `pertisk login`.
async fn ensure_local_auth(client: &reqwest::Client, base: &str) -> Result<()> {
    if load_token().is_some() || !is_loopback_url(base) {
        return Ok(());
    }
    let Some(password) = local_admin_password() else {
        return Ok(());
    };
    let out: TokenResponse = post_json(
        client,
        base,
        "/v1/login",
        &LoginRequest {
            username: "admin".into(),
            password,
        },
    )
    .await
    .context("local admin login")?;
    let path = token_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, &out.token)?;
    Ok(())
}

async fn ensure_iso(client: &reqwest::Client, base: &str, iso: &str) -> Result<String> {
    let path = PathBuf::from(iso);
    if path.is_file() {
        let record: IsoRecord = post_json(
            client,
            base,
            "/v1/isos",
            &ImportIsoRequest {
                path,
                name: None,
                notes: None,
            },
        )
        .await?;
        return Ok(record.name);
    }
    let isos: Vec<IsoRecord> = get_json(client, base, "/v1/isos").await?;
    if isos.iter().any(|item| item.name == iso) {
        return Ok(iso.to_string());
    }
    bail!(
        "ISO '{iso}' is not in the library and is not a file. Import it first: pertisk iso import /path/to.iso"
    )
}

async fn resolve_network(client: &reqwest::Client, base: &str, net: &str) -> Result<NetworkId> {
    if let Ok(id) = net.parse::<NetworkId>() {
        return Ok(id);
    }
    let nets: Vec<NetworkRecord> = get_json(client, base, "/v1/networks").await?;
    nets.into_iter()
        .find(|n| n.name == net)
        .map(|n| n.id)
        .ok_or_else(|| anyhow::anyhow!("network '{net}' not found (id or name)"))
}

fn with_auth(req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    match load_token() {
        Some(token) => req.header("Authorization", format!("Bearer {token}")),
        None => req,
    }
}

fn ws_url(http: &str, path: &str, token: &str) -> String {
    let base = if let Some(rest) = http.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = http.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        format!("ws://{http}")
    };
    format!("{}{path}?token={token}", base.trim_end_matches('/'))
}

async fn attach_console(base: &str, id: VmId) -> Result<()> {
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let token = load_token().context("not logged in (pertisk login)")?;
    let url = ws_url(base, &format!("/v1/vms/{id}/console/ws"), &token);
    let (ws, _) = tokio_tungstenite::connect_async(&url)
        .await
        .with_context(|| format!("websocket {url}"))?;
    let (mut sink, mut stream) = ws.split();
    let mut stdout = tokio::io::stdout();
    let mut stdin = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    loop {
        tokio::select! {
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                        stdout.write_all(text.as_bytes()).await?;
                        stdout.flush().await?;
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Binary(bytes))) => {
                        stdout.write_all(&bytes).await?;
                        stdout.flush().await?;
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) | None => break,
                    Some(Err(err)) => bail!("{err}"),
                    Some(Ok(_)) => {}
                }
            }
            line = stdin.next_line() => {
                match line? {
                    Some(text) => {
                        sink.send(tokio_tungstenite::tungstenite::Message::Text(
                            format!("{text}\n").into(),
                        ))
                        .await?;
                    }
                    None => break,
                }
            }
        }
    }
    Ok(())
}

async fn get_json<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    base: &str,
    path: &str,
) -> Result<T> {
    let response = with_auth(client.get(format!("{base}{path}")))
        .send()
        .await
        .with_context(|| {
            format!("connecting to {base} (is pertiskd running on {DEFAULT_LISTEN}?)")
        })?;
    read_json(response).await
}

async fn post_json<T: serde::de::DeserializeOwned, B: serde::Serialize>(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    body: &B,
) -> Result<T> {
    let response = with_auth(client.post(format!("{base}{path}")))
        .json(body)
        .send()
        .await
        .with_context(|| format!("connecting to {base}"))?;
    read_json(response).await
}

async fn patch_json<T: serde::de::DeserializeOwned, B: serde::Serialize>(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    body: &B,
) -> Result<T> {
    let response = with_auth(client.patch(format!("{base}{path}")))
        .json(body)
        .send()
        .await
        .with_context(|| format!("connecting to {base}"))?;
    read_json(response).await
}

async fn put_json<T: serde::de::DeserializeOwned, B: serde::Serialize>(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    body: &B,
) -> Result<T> {
    let response = with_auth(client.put(format!("{base}{path}")))
        .json(body)
        .send()
        .await
        .with_context(|| format!("connecting to {base}"))?;
    read_json(response).await
}

async fn post_empty<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    base: &str,
    path: &str,
) -> Result<T> {
    let response = with_auth(client.post(format!("{base}{path}")))
        .send()
        .await
        .with_context(|| format!("connecting to {base}"))?;
    read_json(response).await
}

async fn delete(client: &reqwest::Client, base: &str, path: &str) -> Result<()> {
    let response = with_auth(client.delete(format!("{base}{path}")))
        .send()
        .await
        .with_context(|| format!("connecting to {base}"))?;
    if response.status() == reqwest::StatusCode::NO_CONTENT || response.status().is_success() {
        return Ok(());
    }
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    bail!("{status}: {text}");
}

async fn delete_json<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    base: &str,
    path: &str,
) -> Result<T> {
    let response = with_auth(client.delete(format!("{base}{path}")))
        .send()
        .await
        .with_context(|| format!("connecting to {base}"))?;
    read_json(response).await
}

async fn read_json<T: serde::de::DeserializeOwned>(response: reqwest::Response) -> Result<T> {
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        if status.as_u16() == 401 && load_token().is_none() {
            bail!(
                "not logged in (on this node: uses /etc/pertisk/admin automatically; otherwise: pertisk login -u admin -p …)"
            );
        }
        if let Ok(err) = serde_json::from_str::<serde_json::Value>(&text)
            && let Some(msg) = err.get("error").and_then(|v| v.as_str())
        {
            bail!("{status}: {msg}");
        }
        bail!("{status}: {text}");
    }
    serde_json::from_str(&text).with_context(|| format!("decoding response: {text}"))
}

#[cfg(test)]
mod tests {
    use super::is_loopback_url;

    #[test]
    fn loopback_urls() {
        assert!(is_loopback_url("http://127.0.0.1:7480"));
        assert!(is_loopback_url("https://localhost:7443/"));
        assert!(is_loopback_url("http://[::1]:7480"));
        assert!(!is_loopback_url("https://10.1.1.10:7443"));
        assert!(!is_loopback_url("http://pertisk:7480"));
    }
}
