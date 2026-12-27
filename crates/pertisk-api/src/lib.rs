//! Public API types: auth, tasks, audit, OpenAPI.

#![recursion_limit = "256"]

use pertisk_types::{HostInfo, VmId, VmRecord, VmSpec};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Viewer,
    Operator,
    Admin,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Operator => "operator",
            Self::Admin => "admin",
        }
    }

    pub fn rank(self) -> u8 {
        match self {
            Self::Viewer => 1,
            Self::Operator => 2,
            Self::Admin => 3,
        }
    }

    pub fn allows(self, needed: Role) -> bool {
        self.rank() >= needed.rank()
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Role {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "viewer" => Ok(Self::Viewer),
            "operator" => Ok(Self::Operator),
            "admin" => Ok(Self::Admin),
            other => Err(format!("unknown role '{other}'")),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UserRecord {
    pub id: String,
    pub username: String,
    pub role: Role,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TokenResponse {
    pub token: String,
    pub username: String,
    pub role: Role,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateUserRequest {
    pub username: String,
    pub password: String,
    pub role: Role,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpdateUserRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<Role>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChangePasswordRequest {
    pub current_password: String,
    pub new_password: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SettingsResponse {
    pub node_name: String,
    pub notify: NotifySettingsView,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NotifySettingsView {
    pub enabled: bool,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_tls: String,
    pub smtp_user: String,
    /// Always empty on GET; omit or leave empty on PUT to keep the existing password.
    #[serde(default)]
    pub smtp_password: String,
    pub smtp_password_set: bool,
    pub from: String,
    pub recipients: Vec<String>,
    pub events: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpdateSettingsRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify: Option<UpdateNotifyRequest>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpdateNotifyRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smtp_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smtp_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smtp_tls: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smtp_user: Option<String>,
    /// When `Some("")` clears; when omitted keeps existing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smtp_password: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipients: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events: Option<Vec<String>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetPasswordRequest {
    pub new_password: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Running,
    Done,
    Error,
}

impl fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Running => "running",
            Self::Done => "done",
            Self::Error => "error",
        };
        f.write_str(s)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: String,
    pub kind: String,
    pub status: TaskStatus,
    pub actor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub created_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_unix: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AuditEvent {
    pub id: String,
    pub actor: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub created_unix: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateVmRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<VmId>,
    #[serde(flatten)]
    pub spec: VmSpec,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VmList {
    pub vms: Vec<VmRecord>,
}

pub fn vm_path(id: VmId) -> String {
    format!("/v1/vms/{id}")
}

pub fn host_info_tag(info: &HostInfo) -> String {
    format!("{}-{}-{}", info.os, info.arch, info.driver)
}

/// Minimal OpenAPI 3 document for the control-plane API.
pub fn openapi_json() -> serde_json::Value {
    serde_json::json!({
        "openapi": "3.0.3",
        "info": {
            "title": "Pertisk Vms API",
            "version": "0.1.0",
            "description": "Virtualization control plane (single-node or clustered)"
        },
        "servers": [{ "url": "/" }],
        "security": [{ "bearerAuth": [] }],
        "components": {
            "securitySchemes": {
                "bearerAuth": { "type": "http", "scheme": "bearer" }
            }
        },
        "paths": {
            "/v1/health": { "get": { "summary": "Liveness", "security": [] } },
            "/v1/login": { "post": { "summary": "Create an API token", "security": [] } },
            "/v1/session": { "get": { "summary": "Current user" } },
            "/v1/session/password": { "post": { "summary": "Change the current user's password" } },
            "/v1/openapi.json": { "get": { "summary": "This document", "security": [] } },
            "/v1/host": { "get": { "summary": "Host capabilities" } },
            "/v1/host/shutdown": { "post": { "summary": "ACPI-stop guests, then power off this hypervisor" } },
            "/v1/host/reboot": { "post": { "summary": "ACPI-stop guests, then reboot this hypervisor" } },
            "/v1/settings": {
                "get": { "summary": "Node name and mail notification settings" },
                "put": { "summary": "Update node name and mail notification settings" }
            },
            "/v1/settings/mail/test": { "post": { "summary": "Send a test email to shared recipients" } },
            "/v1/metrics": { "get": { "summary": "Cluster live metrics (cpu/mem/disk/net)" } },
            "/v1/metrics/node": { "get": { "summary": "Local node live metrics" } },
            "/v1/events/ws": { "get": { "summary": "Live inventory and metrics websocket (Bearer or ?token=)" } },
            "/v1/vms/{id}/metrics": { "get": { "summary": "Guest live metrics" } },
            "/v1/vms": {
                "get": { "summary": "List VMs" },
                "post": { "summary": "Define a VM" }
            },
            "/v1/vms/{id}": {
                "get": { "summary": "Show VM" },
                "patch": { "summary": "Update VM name, note, console, vCPU, memory, or HA" },
                "delete": { "summary": "Destroy VM" }
            },
            "/v1/vms/{id}/start": { "post": { "summary": "Start VM" } },
            "/v1/vms/{id}/stop": { "post": { "summary": "Stop VM (force power off)" } },
            "/v1/vms/{id}/shutdown": { "post": { "summary": "Shutdown VM (ACPI)" } },
            "/v1/vms/{id}/restart": { "post": { "summary": "Restart VM (hard reset or reboot)" } },
            "/v1/vms/{id}/console": { "get": { "summary": "Console metadata (websocket path)" } },
            "/v1/vms/{id}/console/serial": { "get": { "summary": "Serial log chunk" } },
            "/v1/vms/{id}/console/input": { "post": { "summary": "Write to guest serial" } },
            "/v1/vms/{id}/console/ws": { "get": { "summary": "Interactive serial websocket" } },
            "/v1/vms/{id}/ssh/ws": { "get": { "summary": "Interactive SSH websocket into the guest" } },
            "/v1/vms/{id}/disks": { "post": { "summary": "Attach volume" } },
            "/v1/vms/{id}/cdrom": { "post": { "summary": "Attach ISO" } },
            "/v1/vms/{id}/nics": { "post": { "summary": "Attach NIC" } },
            "/v1/volumes": { "get": { "summary": "List volumes" }, "post": { "summary": "Create volume (replica_count via replicas)" } },
            "/v1/volumes/import": { "post": { "summary": "Upload a disk image as a volume (raw body, 8GiB)" } },
            "/v1/volumes/{id}": { "get": { "summary": "Show volume" }, "patch": { "summary": "Update volume notes" }, "delete": { "summary": "Delete volume" } },
            "/v1/volumes/{id}/rename": { "post": { "summary": "Rename a volume" } },
            "/v1/volumes/{id}/clone": { "post": { "summary": "Clone volume" } },
            "/v1/peer/volumes/ensure": { "post": { "summary": "Peer: create local replica file" } },
            "/v1/peer/volumes/{id}/blob": { "get": { "summary": "Peer: read replica blob" }, "put": { "summary": "Peer: write replica blob" } },
            "/v1/networks": { "get": { "summary": "List networks" }, "post": { "summary": "Create network" } },
            "/v1/networks/{id}": { "get": { "summary": "Show network" }, "patch": { "summary": "Update network notes" }, "delete": { "summary": "Delete network" } },
            "/v1/networks/{id}/rename": { "post": { "summary": "Rename a network" } },
            "/v1/isos": { "get": { "summary": "List ISOs" }, "post": { "summary": "Import ISO from a host path" } },
            "/v1/isos/upload": { "post": { "summary": "Upload an ISO from the browser" } },
            "/v1/isos/cloud-init": { "post": { "summary": "Create a cloud-init NoCloud (cidata) ISO" } },
            "/v1/isos/{name}": { "patch": { "summary": "Update ISO notes" }, "delete": { "summary": "Delete ISO" } },
            "/v1/tasks": { "get": { "summary": "Task log" } },
            "/v1/audit": { "get": { "summary": "Audit events" } },
            "/v1/users": { "get": { "summary": "List users (admin)" }, "post": { "summary": "Create user (admin)" } },
            "/v1/users/{id}": {
                "patch": { "summary": "Update username and/or role (admin)" },
                "delete": { "summary": "Delete user (admin)" }
            },
            "/v1/users/{id}/password": { "post": { "summary": "Set a user's password (admin)" } },
            "/v1/cluster": { "get": { "summary": "Cluster membership and quorum" } },
            "/v1/cluster/join": { "post": { "summary": "Join an existing cluster" } },
            "/v1/cluster/ha": { "post": { "summary": "Arm or disarm HA failover (planned maintenance)" } },
            "/v1/cluster/drain": { "post": { "summary": "Restart-migrate running guests off a node" } },
            "/v1/vms/{id}/migrate": { "post": { "summary": "Restart-migrate VM to another node (not live)" } },
            "/v1/vms/{id}/clone": { "post": { "summary": "Clone a VM or cloud template" } },
            "/v1/vms/{id}/template": { "post": { "summary": "Convert a stopped VM into a cloud template" } },
            "/v1/vms/{id}/backups": {
                "get": { "summary": "List guest disk backups" },
                "post": { "summary": "Export stopped guest disks (optional notes)" }
            },
            "/v1/vms/{id}/backups/{backup_id}": {
                "patch": { "summary": "Rename a backup and/or update its notes" },
                "delete": { "summary": "Delete a guest backup" }
            },
            "/v1/vms/{id}/backups/{backup_id}/restore": { "post": { "summary": "Restore a stopped guest's local disks from a backup" } },
            "/v1/vms/{id}/backup-schedule": {
                "put": { "summary": "Set automatic local-disk backup while the guest is stopped" },
                "delete": { "summary": "Clear the guest backup schedule" }
            },
            "/v1/vms/{id}/snapshot-schedule": {
                "put": { "summary": "Set automatic disk snapshots, including while the guest is running" },
                "delete": { "summary": "Clear the guest snapshot schedule" }
            },
            "/v1/vms/{id}/snapshots": { "post": { "summary": "Snapshot every disk on this guest and store a description" } },
            "/v1/vms/{id}/snapshots/{name}": {
                "patch": { "summary": "Update the description on a guest snapshot" },
                "delete": { "summary": "Remove a snapshot from this guest's disks" }
            },
            "/v1/vms/{id}/snapshots/{name}/restore": { "post": { "summary": "Roll this guest's disks back to a snapshot" } },
            "/v1/vms/{id}/snapshots/{name}/clone": { "post": { "summary": "Create a new guest from a snapshot while the original keeps running" } },
            "/v1/volumes/{id}/snapshots/{name}": {
                "patch": { "summary": "Update the description on a volume snapshot" },
                "delete": { "summary": "Remove one volume snapshot" }
            },
            "/v1/templates": {
                "get": { "summary": "List cloud templates" },
                "post": { "summary": "Create a cloud template from an imported volume (optional notes)" }
            },
            "/v1/templates/import": { "post": { "summary": "Upload a cloud disk image and wrap it as a template (optional notes query)" } },
            "/v1/updates": { "get": { "summary": "List apt packages that can be upgraded on this node" } },
            "/v1/updates/refresh": { "post": { "summary": "apt-get update" } },
            "/v1/updates/upgrade": { "post": { "summary": "apt-get dist-upgrade (in-place; keeps guests)" } },
            "/v1/repositories": {
                "get": { "summary": "List apt repositories" },
                "post": { "summary": "Add an apt repository" },
                "patch": { "summary": "Enable or disable an apt repository" }
            },
            "/v1/node/shell/ws": { "get": { "summary": "Interactive host shell websocket (operator)" } }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_rank() {
        assert!(Role::Admin.allows(Role::Operator));
        assert!(!Role::Viewer.allows(Role::Operator));
    }

    #[test]
    fn openapi_has_login() {
        let doc = openapi_json();
        assert_eq!(doc["openapi"], "3.0.3");
        assert!(doc["paths"]["/v1/login"].is_object());
        assert!(doc["paths"]["/v1/events/ws"].is_object());
    }
}
