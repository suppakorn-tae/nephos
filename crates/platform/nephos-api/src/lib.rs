//! Axum HTTP API, auth, sessions, roles, OpenAPI (utoipa), SSE, console proxy.
//!
//! This crate owns the HTTP surface: the routes, the state they share and the
//! OpenAPI document the dashboard's client is generated from. `nephos serve`
//! mounts [`router`]; `nephos openapi` prints [`openapi`].

pub mod address_map;
pub mod admin_hosts;
pub mod admin_overview;
pub mod admin_settings;
pub mod adoptions;
pub mod agent_config;
pub mod agents;
pub mod auth;
pub mod backup_job;
pub mod catalog;
pub mod config;
mod connections;
pub mod console;
pub mod devices;
pub mod drift;
pub mod health;
pub mod images;
mod ip_pools;
pub mod notifications;
pub mod oidc_group_mappings;
pub mod openapi;
pub mod profile;
pub mod projects;
pub mod resources;
pub mod secgroup_refs;
pub mod sse;
pub mod ssh_keys;
mod stats;
pub mod vm_addons;
pub mod vm_guest;
pub mod vm_metrics;

#[cfg(test)]
mod effective_members_tests;

use std::sync::Arc;

use axum::Router;
use axum::routing::get;
use nephos_store::Database;
use nephos_store::events::EventBus;
use nephos_store::secrets::SecretStore;

pub use config::{Config, ConfigError, Role};
pub use openapi::{ApiDoc, openapi};

/// State shared by every route.
///
/// It is cheap to clone (the database pool is shared) and grows as more
/// handles land (the job engine, the Proxmox client). Routes take only the
/// handles they need.
#[derive(Clone)]
pub struct AppState {
    db: Database,
    events: EventBus,
    auth: auth::AuthState,
    /// How users reach the panel (`NEPHOS_PUBLIC_URL`); used for OIDC
    /// redirect URIs. `None` on a fresh install.
    public_url: Option<String>,
    /// Where agents reach the panel after enrolment (mutual TLS).
    /// Defaults to `https://<host of NEPHOS_PUBLIC_URL>:8443`.
    agent_url: String,
    /// The encrypted secrets store (NFR-02). `None` when no master key file
    /// is configured; OIDC providers that need a client secret then cannot be
    /// created or used.
    secrets: Option<SecretStore>,
    /// Per-kind spec writers for the generic resource routes (ARC-06).
    kind_specs: resources::KindSpecs,
    /// How the console proxy reaches Proxmox (VM-07). `None` until the
    /// server installs one; the console route then answers `503`.
    console: Option<Arc<dyn console::ConsoleBackend>>,
    adoption_reader: Option<Arc<dyn nephos_prov_vm::AdoptionReader>>,
    /// Signs agent certificate requests at enrolment (AD-03). `None` until
    /// the server installs one; enrolment then answers `503`.
    agent_ca: Option<Arc<dyn agents::AgentCa>>,
    /// The engine's cluster gate (NFR-06). `None` when no Proxmox is wired.
    cluster_gate: Option<nephos_engine::gate::ClusterGate>,
    /// The Cloudflare API base URL override (`NEPHOS_CLOUDFLARE_API_BASE`).
    /// `None` uses Cloudflare's real API; tests point it at a fake server.
    cloudflare_api_base: Option<String>,
    /// The Tailscale API base URL override (`NEPHOS_TAILSCALE_API_BASE`).
    /// `None` uses Tailscale's real API; tests point it at a fake server.
    tailscale_api_base: Option<String>,
    gateway_keys: agents::gateways::GatewayKeys,
    /// The read-through VM metrics source (MON-01). `None` until a test
    /// installs one; the metrics route then connects through the configured
    /// Proxmox connection, and answers `503` when there is none.
    vm_metrics: Option<Arc<dyn vm_metrics::VmMetricsSource>>,
    /// The read-through guest agent info source (MON-03). `None` until a
    /// test installs one; the guest route then connects through the
    /// configured Proxmox connection, and answers `503` when there is none.
    vm_guest: Option<Arc<dyn vm_guest::VmGuestSource>>,
    /// The snapshot operations source (STO-05): the provider crate runs the
    /// guarded pve-client calls. `None` until a test installs one; the
    /// snapshot routes then connect through the configured Proxmox
    /// connection, and answer `503` when there is none.
    vm_snapshots: Option<Arc<dyn nephos_prov_vm::VmSnapshots>>,
    /// The pool backup job source (STO-06). `None` until a test installs
    /// one; the route then connects through the configured Proxmox
    /// connection, and answers `503` when there is none.
    backup_job: Option<Arc<dyn backup_job::BackupJobSource>>,
    /// The backup operations source (STO-07, STO-08): the provider crate
    /// runs the guarded pve-client calls. `None` until a test installs one;
    /// the backup routes then connect through the configured Proxmox
    /// connection, and answer `503` when there is none.
    vm_backups: Option<Arc<dyn nephos_prov_vm::VmBackups>>,
    image_import: images::ImportSettings,
    /// Live security-group reference scanner (#725 delete contract): the
    /// Proxmox client the stored connection builds, or a test fake. `None`
    /// until a test installs one; with no connection the delete route fails
    /// closed with the documented 409 instead of recording a deletion it
    /// cannot verify.
    secgroup_refs: Option<Arc<dyn secgroup_refs::SecGroupRefs>>,
}

impl AppState {
    /// Wraps the database (PostgreSQL is the queue and the source of truth,
    /// AD-04) in state the router can share.
    pub fn new(db: Database) -> Self {
        let events = EventBus::new(db.pool().clone());
        // An empty value counts as unset (the repo-wide convention), so both
        // reads filter empty strings before the default derivation.
        let public_url = std::env::var("NEPHOS_PUBLIC_URL")
            .ok()
            .filter(|value| !value.is_empty());
        let agent_url = std::env::var("NEPHOS_AGENT_URL")
            .ok()
            .filter(|value| !value.is_empty())
            .or_else(|| {
                public_url.as_deref().and_then(|url| {
                    agent_config::host_from_url(url).map(|host| format!("https://{host}:8443"))
                })
            })
            .unwrap_or_default();
        // An empty value counts as unset (the repo-wide convention).
        let cloudflare_api_base = std::env::var("NEPHOS_CLOUDFLARE_API_BASE")
            .ok()
            .filter(|value| !value.is_empty());
        let tailscale_api_base = std::env::var("NEPHOS_TAILSCALE_API_BASE")
            .ok()
            .filter(|value| !value.is_empty());
        Self {
            db,
            events,
            auth: auth::AuthState::new(),
            public_url,
            agent_url,
            secrets: SecretStore::from_env().ok(),
            kind_specs: resources::KindSpecs::new(),
            console: None,
            adoption_reader: None,
            agent_ca: None,
            cluster_gate: None,
            cloudflare_api_base,
            tailscale_api_base,
            gateway_keys: agents::gateways::GatewayKeys::default(),
            vm_metrics: None,
            vm_guest: None,
            vm_snapshots: None,
            backup_job: None,
            vm_backups: None,
            image_import: images::ImportSettings::configured(),
            secgroup_refs: None,
        }
    }

    /// Configures the public URL for testing (overrides `NEPHOS_PUBLIC_URL`).
    pub fn with_public_url_for_test(mut self, url: String) -> Self {
        self.public_url = Some(url);
        self
    }

    /// Configures the secrets store for testing (overrides `NEPHOS_MASTER_KEY_FILE`).
    pub fn with_secrets_for_test(mut self, secrets: Option<SecretStore>) -> Self {
        self.secrets = secrets;
        self
    }

    /// Registers the spec writers of the resource kinds this server serves.
    #[must_use]
    pub fn with_kind_specs(mut self, kind_specs: resources::KindSpecs) -> Self {
        self.kind_specs = kind_specs;
        self
    }

    /// The spec writers of the generic resource routes.
    pub fn kind_specs(&self) -> &resources::KindSpecs {
        &self.kind_specs
    }

    /// Installs the backend the console proxy reaches Proxmox through.
    pub fn with_console(mut self, backend: Arc<dyn console::ConsoleBackend>) -> Self {
        self.console = Some(backend);
        self
    }

    /// Shares the engine's cluster gate so `/readyz` can report a read-only
    /// cluster.
    #[must_use]
    pub fn with_cluster_gate(mut self, gate: nephos_engine::gate::ClusterGate) -> Self {
        self.cluster_gate = Some(gate);
        self
    }

    /// Whether Proxmox has no quorum and mutating jobs are paused.
    pub fn cluster_read_only(&self) -> bool {
        self.cluster_gate
            .as_ref()
            .is_some_and(nephos_engine::gate::ClusterGate::is_read_only)
    }

    /// The console backend, if one is installed.
    pub fn console(&self) -> Option<&Arc<dyn console::ConsoleBackend>> {
        self.console.as_ref()
    }

    /// Overrides the read-only adoption provider.
    #[must_use]
    pub fn with_adoption_reader(mut self, reader: Arc<dyn nephos_prov_vm::AdoptionReader>) -> Self {
        self.adoption_reader = Some(reader);
        self
    }

    /// Overrides the read-through VM metrics source (tests install a fake).
    #[must_use]
    pub fn with_vm_metrics(mut self, source: Arc<dyn vm_metrics::VmMetricsSource>) -> Self {
        self.vm_metrics = Some(source);
        self
    }

    /// The VM metrics source: the installed one, or the Proxmox client the
    /// configured connection builds (the adoption route's pattern).
    /// `MetricsError::Unavailable` when neither exists.
    pub(crate) async fn vm_metrics_source(
        &self,
    ) -> Result<Arc<dyn vm_metrics::VmMetricsSource>, vm_metrics::MetricsError> {
        if let Some(source) = &self.vm_metrics {
            return Ok(source.clone());
        }
        let secrets = self
            .secrets()
            .ok_or(vm_metrics::MetricsError::Unavailable)?;
        let client = nephos_prov_vm::connect_pve(self.db().pool(), secrets)
            .await
            .map_err(|_| vm_metrics::MetricsError::Unavailable)?;
        Ok(Arc::new(client))
    }

    /// Overrides the read-through guest agent source (tests install a fake).
    #[must_use]
    pub fn with_vm_guest(mut self, source: Arc<dyn vm_guest::VmGuestSource>) -> Self {
        self.vm_guest = Some(source);
        self
    }

    /// The guest agent source: the installed one, or the Proxmox client the
    /// configured connection builds (the metrics route's pattern).
    /// `GuestError::Unavailable` when neither exists.
    pub(crate) async fn vm_guest_source(
        &self,
    ) -> Result<Arc<dyn vm_guest::VmGuestSource>, vm_guest::GuestError> {
        if let Some(source) = &self.vm_guest {
            return Ok(source.clone());
        }
        let secrets = self.secrets().ok_or(vm_guest::GuestError::Unavailable)?;
        let client = nephos_prov_vm::connect_pve(self.db().pool(), secrets)
            .await
            .map_err(|_| vm_guest::GuestError::Unavailable)?;
        Ok(Arc::new(client))
    }

    /// Overrides the snapshot operations source (tests install a fake).
    #[must_use]
    pub fn with_vm_snapshots(mut self, source: Arc<dyn nephos_prov_vm::VmSnapshots>) -> Self {
        self.vm_snapshots = Some(source);
        self
    }

    /// The snapshot source: the installed one, or the provider the configured
    /// connection builds (the guest route's pattern).
    /// `SnapshotError::Unavailable` when neither exists.
    pub(crate) async fn vm_snapshots_source(
        &self,
    ) -> Result<Arc<dyn nephos_prov_vm::VmSnapshots>, resources::snapshot::SnapshotError> {
        if let Some(source) = &self.vm_snapshots {
            return Ok(source.clone());
        }
        let secrets = self
            .secrets()
            .ok_or(resources::snapshot::SnapshotError::Unavailable)?;
        let service = nephos_prov_vm::PveSnapshots::connect(self.db().pool(), secrets)
            .await
            .map_err(|_| resources::snapshot::SnapshotError::Unavailable)?;
        Ok(Arc::new(service))
    }

    async fn adoption_reader(
        &self,
    ) -> Result<Arc<dyn nephos_prov_vm::AdoptionReader>, adoptions::AdoptionError> {
        if let Some(reader) = &self.adoption_reader {
            return Ok(reader.clone());
        }
        let secrets = self
            .secrets()
            .ok_or(adoptions::AdoptionError::Unavailable)?;
        let client = nephos_prov_vm::connect_pve(self.db().pool(), secrets)
            .await
            .map_err(adoptions::provider_unavailable)?;
        Ok(Arc::new(client))
    }

    /// The database handle.
    pub fn db(&self) -> &Database {
        &self.db
    }

    /// The live event bus behind `GET /api/events` (UX-06).
    pub fn events(&self) -> &EventBus {
        &self.events
    }

    /// The auth state behind sign-in and sessions (AUTH-01).
    pub fn auth(&self) -> &auth::AuthState {
        &self.auth
    }

    /// How users reach the panel (`NEPHOS_PUBLIC_URL`), used for OIDC
    /// redirect URIs. `None` on a fresh install.
    pub fn public_url(&self) -> Option<&str> {
        self.public_url.as_deref()
    }

    /// Where agents reach the panel after enrolment (mutual TLS).
    pub fn agent_url(&self) -> &str {
        &self.agent_url
    }

    /// The encrypted secrets store, if a master key file is configured.
    pub fn secrets(&self) -> Option<&SecretStore> {
        self.secrets.as_ref()
    }

    /// The Cloudflare API base URL override, if configured. `None` uses
    /// Cloudflare's real API; tests point it at a fake server.
    pub fn cloudflare_api_base(&self) -> Option<&str> {
        self.cloudflare_api_base.as_deref()
    }

    /// The Tailscale API base URL override, if configured. `None` uses
    /// Tailscale's real API; tests point it at a fake server.
    pub fn tailscale_api_base(&self) -> Option<&str> {
        self.tailscale_api_base.as_deref()
    }
}

/// Builds the API router.
///
/// `GET /healthz` answers without touching the state; `GET /readyz` checks
/// the database. The auth routes ([`auth::router`]) resolve the session
/// cookie for every request, so a route that needs a caller only has to take
/// [`auth::Caller`]. Later issues add their routes here.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route(health::HEALTHZ_PATH, get(health::healthz))
        .route(health::READYZ_PATH, get(health::readyz))
        .route(sse::EVENTS_PATH, get(sse::events))
        .merge(auth::router(state.clone()))
        .merge(oidc_group_mappings::router(state.clone()))
        .merge(catalog::router(state.clone()))
        .merge(projects::router(state.clone()))
        .merge(address_map::router(state.clone()))
        .merge(admin_hosts::router(state.clone()))
        .merge(admin_overview::router(state.clone()))
        .merge(admin_settings::router(state.clone()))
        .merge(backup_job::router(state.clone()))
        .merge(devices::router(state.clone()))
        .merge(drift::router(state.clone()))
        .merge(adoptions::router(state.clone()))
        .merge(stats::router(state.clone()))
        .merge(vm_metrics::router(state.clone()))
        .merge(vm_addons::router(state.clone()))
        .merge(vm_guest::router(state.clone()))
        .merge(agents::router(state.clone()))
        .merge(connections::router(state.clone()))
        .merge(console::router(state.clone()))
        .merge(images::router(state.clone()))
        .merge(ip_pools::router(state.clone()))
        .merge(resources::router(state.clone()))
        .merge(resources::snapshot::router(state.clone()))
        .merge(resources::backup::router(state.clone()))
        .merge(resources::vpc_firewall::router(state.clone()))
        .merge(ssh_keys::router(state.clone()))
        .merge(profile::router(state.clone()))
        .merge(notifications::router(state.clone()))
        .with_state(state)
}
