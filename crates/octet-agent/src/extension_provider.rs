//! Host-owned lifecycle registry for executable extension provider catalogs.
//!
//! The registry deliberately stores declarations and authorization *state*, not
//! endpoint URLs, headers, credentials, OAuth callbacks, or leases. A process
//! generation owns each entry; teardown and replacement remove that ownership
//! atomically so a stale extension cannot keep a model callable.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::extension_api_v04 as api_v04;

/// Binds private HTTP hooks to one authoritative session owner before an attempt.
/// A process implementation also pins its current connection/generation here;
/// callbacks must never follow a reload into a different owner or generation.
pub trait ProviderRequestHookFactory: Send + Sync {
    /// Create the run-local hook. An extension that cannot take part (stopped,
    /// restarting, retired) returns `Err`; the caller skips it for this run and
    /// reports the returned host-authored reason through `warnings`, matching
    /// Pi, where one failing extension never blocks the provider request.
    /// Failures inside a bound hook are isolated the same way; only an
    /// explicit veto from the extension fails the request.
    fn bind_provider_request_hook(
        &self,
        resource_owner: &str,
        warnings: &ProviderHookWarnings,
    ) -> Result<Option<Arc<dyn octet_ai::ProviderRequestHook>>, String>;
}

/// Host-authored, payload-free notices about provider hooks that were skipped
/// during one run. Deduplicated and bounded; drained into
/// `AgentEvent::ExtensionObservationWarning`.
#[derive(Clone, Default)]
pub struct ProviderHookWarnings(Arc<std::sync::Mutex<Vec<String>>>);

impl ProviderHookWarnings {
    const MAX: usize = 16;

    /// Record one notice unless an identical one is already pending.
    pub fn push(&self, message: String) {
        let mut pending = self.0.lock().unwrap_or_else(|poison| poison.into_inner());
        if pending.len() < Self::MAX && !pending.contains(&message) {
            pending.push(message);
        }
    }

    /// Take every pending notice.
    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|poison| poison.into_inner()))
    }
}

/// Identity of the extension generation which owns a provider catalog entry.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExtensionProviderOwner {
    /// Host-assigned instance identity, stable across a supervised replacement.
    pub extension_instance_id: String,
    /// Monotonic process generation within the extension instance.
    pub generation: u64,
}

/// Non-secret availability state retained for an extension provider.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExtensionProviderAuthorizationStatus {
    /// The host has approved the required authorization boundary.
    Ready,
    /// The provider is parked pending an explicit host-policy/UI action.
    #[default]
    Pending,
    /// The host policy refused the request.
    Denied,
    /// No compatible host policy or credential service is currently available.
    Unavailable,
    /// An earlier authorization was revoked and must not be retried implicitly.
    Revoked,
}

impl ExtensionProviderAuthorizationStatus {
    fn from_wire(status: &str) -> Option<Self> {
        match status {
            "ready" => Some(Self::Ready),
            "pending" => Some(Self::Pending),
            "denied" => Some(Self::Denied),
            "unavailable" => Some(Self::Unavailable),
            "revoked" => Some(Self::Revoked),
            _ => None,
        }
    }

    /// Returns the stable provider authorization wire name.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Pending => "pending",
            Self::Denied => "denied",
            Self::Unavailable => "unavailable",
            Self::Revoked => "revoked",
        }
    }
}

/// Snapshot of one live, secret-free extension provider declaration.
#[derive(Clone, Debug, PartialEq)]
pub struct ExtensionProviderCatalogEntry {
    /// Generation that owns the declaration.
    pub owner: ExtensionProviderOwner,
    /// Secret-free provider metadata.
    pub provider: api_v04::ProviderDefinition,
    /// Current complete model catalog for the provider.
    pub models: Vec<api_v04::ProviderModelDefinition>,
    /// Host-owned authorization availability, with no lease retained.
    pub authorization: ExtensionProviderAuthorizationStatus,
}

/// Host-owned error code for a request whose extension process crashed under it
/// while a supervised replacement is expected.
pub(crate) const CONNECTION_LOST_CODE: &str = "extension_connection_lost";

/// Route selected for a currently callable extension-provider model.
#[derive(Clone, Debug, PartialEq)]
pub struct ExtensionProviderRoute {
    /// Monotonic identity of this registration/authorization revision. Even an
    /// identical replacement or revoke/ready cycle invalidates an older route.
    pub registration_revision: usize,
    /// Generation that owns the provider stream endpoint.
    pub owner: ExtensionProviderOwner,
    /// First generation of the unbroken run of crash replacements that `owner`
    /// belongs to. A crash restart keeps it; a deliberate reload starts a new one.
    pub lineage: u64,
    /// Secret-free provider declaration.
    pub provider: api_v04::ProviderDefinition,
    /// Selected model declaration.
    pub model: api_v04::ProviderModelDefinition,
    /// Validated API 0.4 facts held in the native registration, never the frozen wire model.
    pub model_metadata: Option<crate::extension_process::PiProviderModelMetadata>,
}

/// Host policy for explicit provider OAuth or credential authorization requests.
///
/// Implementations own browser/UI activity and credential storage. They receive
/// no credential value from the extension and must return only a status plus an
/// optional opaque, request-scoped lease. The registry never stores that lease.
pub trait ExtensionProviderAuthorizationPolicy: Send + Sync {
    /// Resolves one explicit authorization request for an owned provider.
    fn authorize(
        &self,
        owner: &ExtensionProviderOwner,
        provider: &api_v04::ProviderDefinition,
        request: &api_v04::ProviderAuthorizationRequest,
    ) -> api_v04::ProviderAuthorizationResult;
}

/// Errors from a lifecycle-owned provider registry operation.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ExtensionProviderRegistryError {
    /// The extension sent malformed secret-free provider metadata.
    #[error("invalid extension provider declaration: {0}")]
    Invalid(String),
    /// A catalog mutation came from a stale or foreign generation.
    #[error("extension provider declaration is stale or foreign")]
    StaleOwner,
    /// A globally unique provider identifier belongs to another extension.
    #[error("extension provider identifier is already owned by another extension")]
    ProviderConflict,
    /// A configured registry bound was exceeded.
    #[error("extension provider registry limit exceeded: {0}")]
    ResourceExhausted(&'static str),
}

#[derive(Clone)]
struct ProviderRecord {
    revision: usize,
    owner: ExtensionProviderOwner,
    provider: api_v04::ProviderDefinition,
    models: BTreeMap<String, api_v04::ProviderModelDefinition>,
    model_admission_revisions: BTreeMap<String, usize>,
    model_metadata: BTreeMap<String, crate::extension_process::PiProviderModelMetadata>,
    authorization: ExtensionProviderAuthorizationStatus,
}

#[derive(Default)]
struct RegistryState {
    revision: usize,
    providers: BTreeMap<String, ProviderRecord>,
    initial_catalog_complete: BTreeSet<ExtensionProviderOwner>,
    /// First generation of the lineage each crash replacement belongs to.
    /// Holds at most the newest replacement and its predecessor per instance.
    lineages: BTreeMap<ExtensionProviderOwner, u64>,
}

impl RegistryState {
    fn lineage(&self, owner: &ExtensionProviderOwner) -> u64 {
        self.lineages
            .get(owner)
            .copied()
            .unwrap_or(owner.generation)
    }
}

/// Shared registry for all executable extension provider declarations.
///
/// A product creates one registry and supplies its clone to each
/// [`crate::ExtensionRuntimeConfig`]. Catalog updates are all-or-nothing and
/// only the current owner generation can mutate or remove an entry.
#[derive(Clone)]
pub struct ExtensionProviderRegistry {
    native_catalog: Arc<std::sync::RwLock<Option<crate::extension_process::NativeProviderCatalog>>>,
    state: Arc<Mutex<RegistryState>>,
    changed: Arc<Condvar>,
    async_changed: Arc<tokio::sync::Notify>,
    authorization_policy: Option<Arc<dyn ExtensionProviderAuthorizationPolicy>>,
}

impl std::fmt::Debug for ExtensionProviderRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = lock_registry(&self.state);
        formatter
            .debug_struct("ExtensionProviderRegistry")
            .field("providers", &state.providers.len())
            .field(
                "initial_catalog_complete_owners",
                &state.initial_catalog_complete.len(),
            )
            .field("revision", &state.revision)
            .field(
                "authorization_policy_configured",
                &self.authorization_policy.is_some(),
            )
            .finish()
    }
}

impl Default for ExtensionProviderRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ExtensionProviderRegistry {
    /// Creates a registry with no authorization policy. Authenticated providers
    /// remain parked until a product installs a policy or explicitly updates
    /// their status; they never fall back to extension-owned credentials.
    pub fn new() -> Self {
        Self {
            native_catalog: Arc::new(std::sync::RwLock::new(None)),
            state: Arc::new(Mutex::new(RegistryState::default())),
            changed: Arc::new(Condvar::new()),
            async_changed: Arc::new(tokio::sync::Notify::new()),
            authorization_policy: None,
        }
    }

    /// Creates a registry using a host-owned authorization policy.
    pub fn with_authorization_policy(
        authorization_policy: Arc<dyn ExtensionProviderAuthorizationPolicy>,
    ) -> Self {
        Self {
            native_catalog: Arc::new(std::sync::RwLock::new(None)),
            state: Arc::new(Mutex::new(RegistryState::default())),
            changed: Arc::new(Condvar::new()),
            async_changed: Arc::new(tokio::sync::Notify::new()),
            authorization_policy: Some(authorization_policy),
        }
    }

    #[allow(missing_docs)]
    pub fn set_native_provider_catalog(
        &self,
        catalog: crate::extension_process::NativeProviderCatalog,
    ) {
        *self
            .native_catalog
            .write()
            .unwrap_or_else(|p| p.into_inner()) = Some(catalog);
    }

    pub(crate) fn native_catalog(&self) -> Option<crate::extension_process::NativeProviderCatalog> {
        self.native_catalog
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Atomically registers a previously absent provider declaration.
    ///
    /// A registration issued after the owner's initial catalog completed (a
    /// late registration from a command or tool handler) is published to
    /// [`Self::snapshot`]/[`Self::resolve`] the moment this call returns; it is
    /// never queued behind a reload. An owner that has not yet completed its
    /// initial batch stays withheld so a partial catalog cannot become
    /// callable.
    pub fn register(
        &self,
        owner: ExtensionProviderOwner,
        request: api_v04::ProviderRegisterParams,
    ) -> Result<api_v04::ProviderCatalogResult, ExtensionProviderRegistryError> {
        self.replace(
            owner,
            request.provider,
            request.models,
            false,
            BTreeMap::new(),
        )
    }

    /// Atomically replaces the complete model set for an owned provider.
    ///
    /// A late update replaces the live declaration immediately and invalidates
    /// every previously resolved route through [`Self::route_is_active`], so a
    /// withdrawn transport can never stay callable.
    pub fn update(
        &self,
        owner: ExtensionProviderOwner,
        request: api_v04::ProviderUpdateParams,
    ) -> Result<api_v04::ProviderCatalogResult, ExtensionProviderRegistryError> {
        self.replace(
            owner,
            request.provider,
            request.models,
            true,
            BTreeMap::new(),
        )
    }

    /// Atomically publish a Pi declaration and validated sidecar in this same
    /// native record. Generation fencing, revision and bounds are shared with
    /// canonical providers; the API 0.3 model and generator remain untouched.
    pub fn replace_pi_provider(
        &self,
        owner: ExtensionProviderOwner,
        request: api_v04::ProviderRegisterParams,
        metadata: BTreeMap<String, crate::extension_process::PiProviderModelMetadata>,
        update: bool,
    ) -> Result<api_v04::ProviderCatalogResult, ExtensionProviderRegistryError> {
        if request.provider.auth.kind != "none"
            || metadata.len() != request.models.len()
            || request
                .models
                .iter()
                .any(|model| !metadata.contains_key(&model.id))
        {
            return Err(ExtensionProviderRegistryError::Invalid(
                "invalid Pi provider facts".into(),
            ));
        }
        for facts in metadata.values() {
            facts
                .validate()
                .map_err(ExtensionProviderRegistryError::Invalid)?;
        }
        self.replace(owner, request.provider, request.models, update, metadata)
    }

    /// Removes a provider only when it belongs to the calling generation.
    ///
    /// Removal is immediate for late callers: the declaration disappears from
    /// [`Self::snapshot`]/[`Self::resolve`] and every resolved route stops being
    /// active before this call returns.
    pub fn unregister(
        &self,
        owner: &ExtensionProviderOwner,
        provider_id: &str,
    ) -> Result<api_v04::ProviderCatalogResult, ExtensionProviderRegistryError> {
        validate_identifier(provider_id, "provider_id")?;
        let mut state = lock_registry(&self.state);
        let Some(record) = state.providers.get(provider_id) else {
            return Err(ExtensionProviderRegistryError::StaleOwner);
        };
        if &record.owner != owner {
            return Err(ExtensionProviderRegistryError::StaleOwner);
        }
        state.providers.remove(provider_id);
        state.revision = state.revision.saturating_add(1);
        let result = catalog_result(state.revision, Vec::new(), Vec::new());
        drop(state);
        self.notify_changed();
        Ok(result)
    }

    /// Removes every declaration and completion state still owned by one exact
    /// process generation.
    ///
    /// This is idempotent and intentionally ignores a newer replacement with
    /// the same instance identity.
    pub fn remove_owner(&self, owner: &ExtensionProviderOwner) {
        let mut state = lock_registry(&self.state);
        let removed = state
            .providers
            .iter()
            .filter_map(|(id, record)| (&record.owner == owner).then_some(id.clone()))
            .collect::<Vec<_>>();
        let completion_removed = state.initial_catalog_complete.remove(owner);
        let changed = !removed.is_empty() || completion_removed;
        if changed {
            for id in removed {
                state.providers.remove(&id);
            }
            state.revision = state.revision.saturating_add(1);
        }
        drop(state);
        if changed {
            self.notify_changed();
        }
    }

    /// Records that `replacement` takes over from the crashed `previous` in the
    /// same instance. Call it before the replacement can publish its catalog.
    pub(crate) fn record_crash_replacement(
        &self,
        previous: &ExtensionProviderOwner,
        replacement: &ExtensionProviderOwner,
    ) {
        let mut state = lock_registry(&self.state);
        let lineage = state.lineage(previous);
        state.lineages.retain(|owner, _| {
            owner.extension_instance_id != replacement.extension_instance_id || owner == previous
        });
        state.lineages.insert(replacement.clone(), lineage);
    }

    /// The callable route that continues `route` on `owner`: the same model,
    /// declared again by a crash replacement of the process that declared it.
    pub(crate) fn crash_successor(
        &self,
        route: &ExtensionProviderRoute,
        owner: &ExtensionProviderOwner,
    ) -> Option<ExtensionProviderRoute> {
        self.resolve(&route.provider.id, &route.model.id)
            .filter(|successor| {
                successor.owner == *owner
                    && owner.extension_instance_id == route.owner.extension_instance_id
                    && successor.lineage == route.lineage
                    && successor.provider == route.provider
                    && successor.model == route.model
                    && successor.model_metadata == route.model_metadata
            })
    }

    /// Whether `owner` is the process that declared `route` or one of its crash
    /// replacements.
    pub(crate) fn owner_continues(
        &self,
        route: &ExtensionProviderRoute,
        owner: &ExtensionProviderOwner,
    ) -> bool {
        owner.extension_instance_id == route.owner.extension_instance_id
            && lock_registry(&self.state).lineage(owner) == route.lineage
    }

    /// Whether `owner` finished declaring its initial providers.
    pub(crate) fn initial_catalog_is_complete(&self, owner: &ExtensionProviderOwner) -> bool {
        lock_registry(&self.state)
            .initial_catalog_complete
            .contains(owner)
    }

    /// Marks an owner's complete initial provider-registration batch as settled.
    ///
    /// The API 0.3 `providers/complete` notification is intentionally
    /// idempotent so a retry cannot turn a completed catalog into a partial
    /// one. Declarations remain non-callable until this signal arrives.
    pub fn complete_initial_catalog(&self, owner: &ExtensionProviderOwner) {
        let mut state = lock_registry(&self.state);
        let changed = state.initial_catalog_complete.insert(owner.clone());
        if changed {
            state.revision = state.revision.saturating_add(1);
        }
        drop(state);
        if changed {
            self.notify_changed();
        }
    }

    /// Returns the current non-secret registry revision and completed
    /// declarations.
    ///
    /// Catalog entries belonging to an owner that has not completed its initial
    /// registration batch are deliberately withheld. This keeps compatibility
    /// timeout behavior fail-closed instead of publishing a partial catalog.
    pub fn snapshot(&self) -> (usize, Vec<ExtensionProviderCatalogEntry>) {
        let state = lock_registry(&self.state);
        let entries = state
            .providers
            .values()
            .filter(|record| state.initial_catalog_complete.contains(&record.owner))
            .map(catalog_entry)
            .collect();
        (state.revision, entries)
    }

    /// Returns every recorded declaration with whether its owning generation
    /// completed its initial registration batch.
    ///
    /// Unlike [`Self::snapshot`] this includes owners that are still collecting
    /// their initial batch, so an inspection surface can tell a parked
    /// declaration from a callable one. `complete == false` entries are never
    /// live and must not be projected.
    pub fn recorded_providers(&self) -> Vec<(ExtensionProviderCatalogEntry, bool)> {
        let state = lock_registry(&self.state);
        state
            .providers
            .values()
            .map(|record| {
                (
                    catalog_entry(record),
                    state.initial_catalog_complete.contains(&record.owner),
                )
            })
            .collect()
    }

    /// Waits for every supplied process owner to complete its initial provider
    /// registration batch.
    ///
    /// API 0.3 extensions can issue reverse registrations only after their
    /// initialize response is written. Hosts that need provider models at
    /// startup use this bounded barrier rather than assuming initialization
    /// itself implies a complete catalog. `false` means the compatibility
    /// deadline elapsed; any declarations of an incomplete owner stay hidden.
    pub fn wait_for_owners(&self, owners: &[ExtensionProviderOwner], timeout: Duration) -> bool {
        let owners = owners.iter().cloned().collect::<BTreeSet<_>>();
        if owners.is_empty() {
            return true;
        }
        let deadline = Instant::now() + timeout;
        let mut state = lock_registry(&self.state);
        loop {
            if owners
                .iter()
                .all(|owner| state.initial_catalog_complete.contains(owner))
            {
                return true;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (next, _) = self
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next;
        }
    }

    /// Resolves a callable route by provider and local model identifier.
    pub fn resolve(&self, provider_id: &str, model_id: &str) -> Option<ExtensionProviderRoute> {
        let state = lock_registry(&self.state);
        let record = state.providers.get(provider_id)?;
        (state.initial_catalog_complete.contains(&record.owner)
            && record.authorization == ExtensionProviderAuthorizationStatus::Ready)
            .then(|| {
                record
                    .models
                    .get(model_id)
                    .map(|model| ExtensionProviderRoute {
                        registration_revision: record.revision,
                        owner: record.owner.clone(),
                        lineage: state.lineage(&record.owner),
                        provider: record.provider.clone(),
                        model: model.clone(),
                        model_metadata: record.model_metadata.get(model_id).cloned(),
                    })
            })?
    }

    pub(crate) fn admit_route(
        &self,
        expected: &ExtensionProviderRoute,
        enqueue: impl FnOnce(),
    ) -> Option<ExtensionProviderRoute> {
        let state = lock_registry(&self.state);
        let record = state.providers.get(&expected.provider.id)?;
        if !state.initial_catalog_complete.contains(&expected.owner)
            || record.owner != expected.owner
            || record.authorization != ExtensionProviderAuthorizationStatus::Ready
            || record.provider != expected.provider
            || record.models.get(&expected.model.id) != Some(&expected.model)
            || record.model_metadata.get(&expected.model.id) != expected.model_metadata.as_ref()
            || record.model_admission_revisions[&expected.model.id] > expected.registration_revision
        {
            return None;
        }
        let route = ExtensionProviderRoute {
            registration_revision: record.revision,
            owner: record.owner.clone(),
            lineage: state.lineage(&record.owner),
            provider: record.provider.clone(),
            model: expected.model.clone(),
            model_metadata: expected.model_metadata.clone(),
        };
        enqueue();
        Some(route)
    }

    #[allow(missing_docs)]
    pub fn route_has_continuous_authority(&self, route: &ExtensionProviderRoute) -> bool {
        self.admit_route(route, || {}).is_some()
    }

    /// Returns whether this exact route is still current and callable.
    ///
    /// Stream transports use this immediately before accepting a request and
    /// while consuming events. A catalog replacement, owner cutover, or host
    /// authorization revocation therefore cannot leave a previously resolved
    /// route callable.
    pub fn route_is_active(&self, route: &ExtensionProviderRoute) -> bool {
        let state = lock_registry(&self.state);
        let Some(record) = state.providers.get(&route.provider.id) else {
            return false;
        };
        state.initial_catalog_complete.contains(&route.owner)
            && record.revision == route.registration_revision
            && record.owner == route.owner
            && record.authorization == ExtensionProviderAuthorizationStatus::Ready
            && record.provider == route.provider
            && record.models.get(&route.model.id) == Some(&route.model)
            && record.model_metadata.get(&route.model.id) == route.model_metadata.as_ref()
    }

    /// Waits until this exact route is withdrawn, replaced, or deauthorized.
    /// Register before checking activity so an idle stream cannot miss a
    /// concurrent catalog change while waiting for its next transport event.
    pub(crate) async fn route_invalidated(&self, route: &ExtensionProviderRoute) {
        loop {
            let changed = self.async_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.route_is_active(route) {
                return;
            }
            changed.await;
        }
    }

    fn notify_changed(&self) {
        self.changed.notify_all();
        self.async_changed.notify_waiters();
    }

    /// Changes non-secret availability after a host UI/configuration refresh.
    ///
    /// The caller cannot install a lease here; leases remain request-scoped and
    /// are only returned from [`Self::request_authorization`].
    pub fn set_authorization_status(
        &self,
        owner: &ExtensionProviderOwner,
        provider_id: &str,
        status: ExtensionProviderAuthorizationStatus,
    ) -> Result<(), ExtensionProviderRegistryError> {
        let mut state = lock_registry(&self.state);
        let revision = state.revision.saturating_add(1);
        let record = state
            .providers
            .get_mut(provider_id)
            .ok_or(ExtensionProviderRegistryError::StaleOwner)?;
        if &record.owner != owner {
            return Err(ExtensionProviderRegistryError::StaleOwner);
        }
        let changed = record.authorization != status;
        if changed {
            record.authorization = status;
            record.revision = revision;
            record
                .model_admission_revisions
                .values_mut()
                .for_each(|value| *value = revision);
            state.revision = revision;
        }
        drop(state);
        if changed {
            self.notify_changed();
        }
        Ok(())
    }

    /// Applies one explicit host-policy authorization request.
    ///
    /// No response value is persisted except its status. A policy that is not
    /// configured returns `unavailable`; callers should park rather than retry
    /// it until an explicit configuration/UI refresh occurs.
    pub fn request_authorization(
        &self,
        owner: &ExtensionProviderOwner,
        request: api_v04::ProviderAuthorizationRequest,
    ) -> Result<api_v04::ProviderAuthorizationResult, ExtensionProviderRegistryError> {
        validate_authorization_request(&request)?;
        let provider = {
            let state = lock_registry(&self.state);
            let record = state
                .providers
                .get(&request.provider_id)
                .ok_or(ExtensionProviderRegistryError::StaleOwner)?;
            if &record.owner != owner {
                return Err(ExtensionProviderRegistryError::StaleOwner);
            }
            record.provider.clone()
        };
        validate_requested_scopes(&provider.auth, request.scopes.as_deref())?;
        let result = if request.action == "revoke" {
            match &self.authorization_policy {
                Some(policy) => policy.authorize(owner, &provider, &request),
                // Revocation is fail-closed even when no credential service is
                // currently configured: a caller's explicit request must never
                // leave an earlier Ready route callable.
                None => api_v04::ProviderAuthorizationResult {
                    status: "revoked".to_owned(),
                    lease: None,
                },
            }
        } else {
            match (&provider.auth.kind[..], &self.authorization_policy) {
                ("none", _) => api_v04::ProviderAuthorizationResult {
                    status: "ready".to_owned(),
                    lease: None,
                },
                (_, Some(policy)) => policy.authorize(owner, &provider, &request),
                (_, None) => api_v04::ProviderAuthorizationResult {
                    status: "unavailable".to_owned(),
                    lease: None,
                },
            }
        };
        validate_authorization_result(&result)?;
        if request.action == "revoke" && result.status == "ready" {
            return Err(ExtensionProviderRegistryError::Invalid(
                "a provider revocation cannot leave the route ready".into(),
            ));
        }
        let status = ExtensionProviderAuthorizationStatus::from_wire(&result.status)
            .expect("validated authorization status");
        self.set_authorization_status(owner, &request.provider_id, status)?;
        Ok(result)
    }

    fn replace(
        &self,
        owner: ExtensionProviderOwner,
        provider: api_v04::ProviderDefinition,
        models: Vec<api_v04::ProviderModelDefinition>,
        update_only: bool,
        model_metadata: BTreeMap<String, crate::extension_process::PiProviderModelMetadata>,
    ) -> Result<api_v04::ProviderCatalogResult, ExtensionProviderRegistryError> {
        validate_provider(&provider, &models)?;
        let provider_id = provider.id.clone();
        let model_ids = models
            .iter()
            .map(|model| format!("{provider_id}/{}", model.id))
            .collect::<Vec<_>>();
        let model_map = models
            .into_iter()
            .map(|model| (model.id.clone(), model))
            .collect::<BTreeMap<_, _>>();
        let authorization = authorization_for(&provider.auth);
        let mut state = lock_registry(&self.state);
        match state.providers.get(&provider_id) {
            Some(existing)
                if existing.owner.extension_instance_id != owner.extension_instance_id =>
            {
                return Err(ExtensionProviderRegistryError::ProviderConflict);
            }
            Some(existing) if existing.owner.generation > owner.generation => {
                return Err(ExtensionProviderRegistryError::StaleOwner);
            }
            Some(existing) if !update_only && existing.owner == owner => {
                return Err(ExtensionProviderRegistryError::ProviderConflict);
            }
            None if update_only => return Err(ExtensionProviderRegistryError::StaleOwner),
            _ => {}
        }
        let replacing_models = state
            .providers
            .get(&provider_id)
            .map_or(0, |record| record.models.len());
        let next_providers = if state.providers.contains_key(&provider_id) {
            state.providers.len()
        } else {
            state.providers.len().saturating_add(1)
        };
        if next_providers > api_v04::MAX_PROVIDERS {
            return Err(ExtensionProviderRegistryError::ResourceExhausted(
                "providers",
            ));
        }
        let model_count = state
            .providers
            .values()
            .map(|record| record.models.len())
            .sum::<usize>()
            .saturating_sub(replacing_models)
            .saturating_add(model_map.len());
        if model_count > api_v04::MAX_PROVIDER_MODELS {
            return Err(ExtensionProviderRegistryError::ResourceExhausted(
                "provider models",
            ));
        }
        let revision = state.revision.saturating_add(1);
        let previous = state.providers.get(&provider_id).filter(|record| {
            record.owner == owner
                && record.provider == provider
                && record.authorization == authorization
        });
        let model_admission_revisions = model_map
            .iter()
            .map(|(id, model)| {
                let unchanged = previous.filter(|record| {
                    record.models.get(id) == Some(model)
                        && record.model_metadata.get(id) == model_metadata.get(id)
                });
                let admission_revision = unchanged
                    .map(|record| record.model_admission_revisions[id])
                    .unwrap_or(revision);
                (id.clone(), admission_revision)
            })
            .collect();
        state.providers.insert(
            provider_id.clone(),
            ProviderRecord {
                revision,
                owner,
                provider,
                models: model_map,
                model_admission_revisions,
                model_metadata,
                authorization,
            },
        );
        state.revision = revision;
        let result = catalog_result(state.revision, vec![provider_id], model_ids);
        drop(state);
        self.notify_changed();
        Ok(result)
    }
}

fn lock_registry(state: &Arc<Mutex<RegistryState>>) -> std::sync::MutexGuard<'_, RegistryState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn catalog_entry(record: &ProviderRecord) -> ExtensionProviderCatalogEntry {
    ExtensionProviderCatalogEntry {
        owner: record.owner.clone(),
        provider: record.provider.clone(),
        models: record.models.values().cloned().collect(),
        authorization: record.authorization,
    }
}

fn catalog_result(
    revision: usize,
    provider_ids: Vec<String>,
    model_ids: Vec<String>,
) -> api_v04::ProviderCatalogResult {
    api_v04::ProviderCatalogResult {
        revision,
        provider_ids,
        model_ids,
    }
}

fn authorization_for(
    auth: &api_v04::ProviderAuthRequirement,
) -> ExtensionProviderAuthorizationStatus {
    if auth.kind == "none" {
        ExtensionProviderAuthorizationStatus::Ready
    } else {
        ExtensionProviderAuthorizationStatus::Pending
    }
}

fn validate_provider(
    provider: &api_v04::ProviderDefinition,
    models: &[api_v04::ProviderModelDefinition],
) -> Result<(), ExtensionProviderRegistryError> {
    validate_identifier(&provider.id, "provider id")?;
    validate_label(&provider.label, "provider label")?;
    validate_auth_requirement(&provider.auth)?;
    if models.len() > api_v04::MAX_PROVIDER_MODELS {
        return Err(ExtensionProviderRegistryError::ResourceExhausted(
            "provider models",
        ));
    }
    let mut ids = BTreeMap::new();
    for model in models {
        validate_identifier(&model.id, "model id")?;
        if ids.insert(&model.id, ()).is_some() {
            return Err(ExtensionProviderRegistryError::Invalid(
                "provider model identifiers must be unique".into(),
            ));
        }
        if model.api_name.trim().is_empty()
            || model.api_name.len() > api_v04::MAX_PROVIDER_ID_BYTES
            || model.api_name.chars().any(char::is_control)
        {
            return Err(ExtensionProviderRegistryError::Invalid(
                "model api_name is invalid".into(),
            ));
        }
        if let Some(label) = &model.display_name {
            validate_label(label, "model display_name")?;
        }
        if model.context_window == 0 || model.max_output_tokens == 0 {
            return Err(ExtensionProviderRegistryError::Invalid(
                "model token limits must be greater than zero".into(),
            ));
        }
        if model.max_output_tokens > model.context_window {
            return Err(ExtensionProviderRegistryError::Invalid(
                "model max_output_tokens exceeds context_window".into(),
            ));
        }
        if model.capabilities.parallel_tool_calls && !model.capabilities.tools {
            return Err(ExtensionProviderRegistryError::Invalid(
                "parallel_tool_calls requires tools".into(),
            ));
        }
    }
    Ok(())
}

fn validate_auth_requirement(
    auth: &api_v04::ProviderAuthRequirement,
) -> Result<(), ExtensionProviderRegistryError> {
    match auth.kind.as_str() {
        "none" => {
            if auth.subject.is_some() || auth.scopes.is_some() {
                return Err(ExtensionProviderRegistryError::Invalid(
                    "unauthenticated providers cannot declare authorization metadata".into(),
                ));
            }
        }
        "oauth" => {
            let subject = auth.subject.as_deref().ok_or_else(|| {
                ExtensionProviderRegistryError::Invalid("OAuth providers require subject".into())
            })?;
            validate_identifier(subject, "OAuth subject")?;
            validate_scopes(auth.scopes.as_deref())?;
        }
        "host_credential" => {
            let subject = auth.subject.as_deref().ok_or_else(|| {
                ExtensionProviderRegistryError::Invalid(
                    "host credential providers require subject".into(),
                )
            })?;
            validate_identifier(subject, "credential subject")?;
            if auth.scopes.is_some() {
                return Err(ExtensionProviderRegistryError::Invalid(
                    "host credential providers cannot declare OAuth scopes".into(),
                ));
            }
        }
        _ => {
            return Err(ExtensionProviderRegistryError::Invalid(
                "unknown provider authentication kind".into(),
            ));
        }
    }
    Ok(())
}

fn validate_authorization_request(
    request: &api_v04::ProviderAuthorizationRequest,
) -> Result<(), ExtensionProviderRegistryError> {
    validate_identifier(&request.provider_id, "provider_id")?;
    if !matches!(request.action.as_str(), "authorize" | "refresh" | "revoke") {
        return Err(ExtensionProviderRegistryError::Invalid(
            "unknown authorization action".into(),
        ));
    }
    validate_scopes(request.scopes.as_deref())
}

fn validate_requested_scopes(
    auth: &api_v04::ProviderAuthRequirement,
    requested: Option<&[String]>,
) -> Result<(), ExtensionProviderRegistryError> {
    let Some(requested) = requested else {
        return Ok(());
    };
    match auth.kind.as_str() {
        "oauth" => {
            let declared = auth.scopes.as_deref().ok_or_else(|| {
                ExtensionProviderRegistryError::Invalid(
                    "OAuth provider did not declare scopes for this authorization request".into(),
                )
            })?;
            if requested.iter().any(|scope| !declared.contains(scope)) {
                return Err(ExtensionProviderRegistryError::Invalid(
                    "authorization request exceeds the provider's declared OAuth scopes".into(),
                ));
            }
        }
        "none" | "host_credential" => {
            return Err(ExtensionProviderRegistryError::Invalid(
                "only OAuth providers may request authorization scopes".into(),
            ));
        }
        _ => {
            return Err(ExtensionProviderRegistryError::Invalid(
                "unknown provider authentication kind".into(),
            ));
        }
    }
    Ok(())
}

fn validate_authorization_result(
    result: &api_v04::ProviderAuthorizationResult,
) -> Result<(), ExtensionProviderRegistryError> {
    if ExtensionProviderAuthorizationStatus::from_wire(&result.status).is_none() {
        return Err(ExtensionProviderRegistryError::Invalid(
            "unknown authorization status".into(),
        ));
    }
    if let Some(lease) = &result.lease {
        if !is_opaque(lease, api_v04::MAX_PROVIDER_AUTH_LEASE_BYTES) {
            return Err(ExtensionProviderRegistryError::Invalid(
                "authorization lease is not an opaque bounded identifier".into(),
            ));
        }
    }
    if result.status != "ready" && result.lease.is_some() {
        return Err(ExtensionProviderRegistryError::Invalid(
            "only ready authorization responses may carry a lease".into(),
        ));
    }
    Ok(())
}

fn validate_scopes(scopes: Option<&[String]>) -> Result<(), ExtensionProviderRegistryError> {
    let Some(scopes) = scopes else {
        return Ok(());
    };
    if scopes.len() > api_v04::MAX_PROVIDER_AUTH_SCOPES {
        return Err(ExtensionProviderRegistryError::ResourceExhausted(
            "authorization scopes",
        ));
    }
    let mut seen = BTreeMap::new();
    for scope in scopes {
        if !is_opaque(scope, api_v04::MAX_PROVIDER_ID_BYTES)
            || scope.chars().any(char::is_whitespace)
            || seen.insert(scope, ()).is_some()
        {
            return Err(ExtensionProviderRegistryError::Invalid(
                "authorization scopes must be unique bounded opaque names".into(),
            ));
        }
    }
    Ok(())
}

fn validate_identifier(value: &str, label: &str) -> Result<(), ExtensionProviderRegistryError> {
    if value.len() > api_v04::MAX_PROVIDER_ID_BYTES
        || value.is_empty()
        || !value.is_ascii()
        || !value.as_bytes()[0].is_ascii_lowercase()
        || !value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
        })
    {
        return Err(ExtensionProviderRegistryError::Invalid(format!(
            "{label} must be a lowercase ASCII identifier"
        )));
    }
    Ok(())
}

fn validate_label(value: &str, label: &str) -> Result<(), ExtensionProviderRegistryError> {
    if value.trim().is_empty()
        || value.len() > api_v04::MAX_PROVIDER_LABEL_BYTES
        || value.chars().any(char::is_control)
    {
        return Err(ExtensionProviderRegistryError::Invalid(format!(
            "{label} is invalid"
        )));
    }
    Ok(())
}

fn is_opaque(value: &str, maximum: usize) -> bool {
    !value.is_empty()
        && value.len() <= maximum
        && value.is_ascii()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(generation: u64) -> ExtensionProviderOwner {
        ExtensionProviderOwner {
            extension_instance_id: "extension-1".into(),
            generation,
        }
    }

    fn provider() -> api_v04::ProviderDefinition {
        api_v04::ProviderDefinition {
            id: "fixture".into(),
            label: "Fixture".into(),
            auth: api_v04::ProviderAuthRequirement {
                kind: "none".into(),
                subject: None,
                scopes: None,
            },
        }
    }

    fn model() -> api_v04::ProviderModelDefinition {
        api_v04::ProviderModelDefinition {
            id: "model".into(),
            api_name: "fixture-model".into(),
            protocol: "openai_chat".into(),
            context_window: 32_768,
            max_output_tokens: 4_096,
            capabilities: api_v04::ProviderModelCapabilities {
                tools: true,
                parallel_tool_calls: false,
                structured_output: true,
                reasoning: false,
            },
            display_name: None,
        }
    }

    fn register_params(provider_id: &str, model_id: &str) -> api_v04::ProviderRegisterParams {
        let mut provider = provider();
        provider.id = provider_id.into();
        let mut model = model();
        model.id = model_id.into();
        model.api_name = model_id.into();
        api_v04::ProviderRegisterParams {
            provider,
            models: vec![model],
        }
    }

    #[test]
    fn route_admission_orders_registry_mutation_with_enqueue() {
        let registry = ExtensionProviderRegistry::new();
        registry
            .register(owner(1), register_params("alpha", "alpha-model"))
            .unwrap();
        registry.complete_initial_catalog(&owner(1));
        let route = registry.resolve("alpha", "alpha-model").unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let admitting = registry.clone();
        let expected = route.clone();
        let admission = std::thread::spawn(move || {
            admitting
                .admit_route(&expected, || {
                    assert!(matches!(
                        admitting.state.try_lock(),
                        Err(std::sync::TryLockError::WouldBlock)
                    ));
                    entered_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                })
                .unwrap()
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let mutating = registry.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        let mutation = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let mut request = register_params("alpha", "alpha-model");
            request.models[0].context_window += 1;
            mutating
                .update(
                    owner(1),
                    api_v04::ProviderUpdateParams {
                        provider: request.provider,
                        models: request.models,
                    },
                )
                .unwrap();
            finished_tx.send(()).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        release_tx.send(()).unwrap();
        finished_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let admitted = admission.join().unwrap();
        mutation.join().unwrap();
        assert_eq!(admitted, route);
        assert!(!registry.route_is_active(&admitted));
        assert!(registry
            .admit_route(&route, || panic!("stale route enqueued"))
            .is_none());
        let current = registry.resolve("alpha", "alpha-model").unwrap();
        assert_eq!(registry.admit_route(&current, || {}), Some(current));
    }

    #[tokio::test]
    async fn idle_route_waiters_wake_on_every_authoritative_invalidation() {
        for mutation in ["unregister", "replace", "owner", "authorization"] {
            let registry = ExtensionProviderRegistry::new();
            registry
                .register(owner(1), register_params("alpha", "alpha-model"))
                .unwrap();
            registry.complete_initial_catalog(&owner(1));
            let route = registry.resolve("alpha", "alpha-model").unwrap();
            let invalidated = registry.route_invalidated(&route);
            tokio::pin!(invalidated);
            assert!(futures_util::poll!(invalidated.as_mut()).is_pending());

            registry
                .register(owner(1), register_params("beta", "beta-model"))
                .unwrap();
            assert!(
                futures_util::poll!(invalidated.as_mut()).is_pending(),
                "an unrelated catalog change cannot cancel the active route"
            );
            match mutation {
                "unregister" => {
                    registry.unregister(&owner(1), "alpha").unwrap();
                }
                "replace" => {
                    let request = register_params("alpha", "alpha-model");
                    registry
                        .update(
                            owner(1),
                            api_v04::ProviderUpdateParams {
                                provider: request.provider,
                                models: request.models,
                            },
                        )
                        .unwrap();
                }
                "owner" => registry.remove_owner(&owner(1)),
                "authorization" => registry
                    .set_authorization_status(
                        &owner(1),
                        "alpha",
                        ExtensionProviderAuthorizationStatus::Revoked,
                    )
                    .unwrap(),
                _ => unreachable!(),
            }
            tokio::time::timeout(Duration::from_secs(1), invalidated)
                .await
                .expect("a withdrawn idle route must wake without another stream event");
            tokio::time::timeout(Duration::from_secs(1), registry.route_invalidated(&route))
                .await
                .expect("a route withdrawn before listener registration must settle immediately");
        }
    }

    #[test]
    fn late_registration_after_initial_completion_is_callable_without_reload() {
        let registry = ExtensionProviderRegistry::new();
        registry
            .register(owner(1), register_params("alpha", "alpha-model"))
            .expect("initial registration");
        registry.complete_initial_catalog(&owner(1));
        let initial_revision = registry.snapshot().0;

        // A declaration published after the owner's batch settled is a late
        // registration: it becomes callable immediately, with no second
        // `providers/complete` and no reload.
        registry
            .register(owner(1), register_params("beta", "beta-model"))
            .expect("late registration");
        let route = registry
            .resolve("beta", "beta-model")
            .expect("late route is callable");
        assert_eq!(route.owner, owner(1));
        assert!(registry.route_is_active(&route));

        let (revision, entries) = registry.snapshot();
        assert!(revision > initial_revision);
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|entry| entry.owner == owner(1)));
        assert!(registry
            .recorded_providers()
            .iter()
            .all(|(_, complete)| *complete));
    }

    #[test]
    fn late_registration_stays_withheld_until_the_initial_batch_completes() {
        let registry = ExtensionProviderRegistry::new();
        registry
            .register(owner(1), register_params("late", "late-model"))
            .expect("recording before completion");

        // Recording is not publication: an owner still collecting its initial
        // batch can never expose a partial catalog.
        assert!(registry.snapshot().1.is_empty());
        assert!(registry.resolve("late", "late-model").is_none());
        let recorded = registry.recorded_providers();
        assert_eq!(recorded.len(), 1);
        assert!(
            !recorded[0].1,
            "an incomplete initial batch must be reported as not live"
        );

        registry.complete_initial_catalog(&owner(1));
        assert!(registry.resolve("late", "late-model").is_some());
        assert_eq!(registry.snapshot().1.len(), 1);
    }

    #[test]
    fn duplicate_and_foreign_late_registrations_cannot_replace_the_original_route() {
        let registry = ExtensionProviderRegistry::new();
        registry
            .register(owner(1), register_params("fixture", "model"))
            .expect("initial registration");
        registry.complete_initial_catalog(&owner(1));

        // Repeated `providers/register` for the same owner is a conflict, not
        // an implicit update. A late replacement must use `providers/update`.
        assert_eq!(
            registry
                .register(owner(1), register_params("fixture", "model"))
                .unwrap_err(),
            ExtensionProviderRegistryError::ProviderConflict
        );

        // Another extension instance cannot adopt the identifier, and it cannot
        // unregister through a forged owner.
        let foreign = ExtensionProviderOwner {
            extension_instance_id: "extension-2".into(),
            generation: 9,
        };
        assert_eq!(
            registry
                .register(foreign.clone(), register_params("fixture", "model"))
                .unwrap_err(),
            ExtensionProviderRegistryError::ProviderConflict
        );
        assert_eq!(
            registry.unregister(&foreign, "fixture").unwrap_err(),
            ExtensionProviderRegistryError::StaleOwner
        );
        assert_eq!(
            registry.resolve("fixture", "model").unwrap().owner,
            owner(1)
        );
    }

    #[test]
    fn identical_replacement_and_authorization_aba_cannot_revive_a_route() {
        let registry = ExtensionProviderRegistry::new();
        registry
            .register(owner(1), register_params("fixture", "model"))
            .unwrap();
        registry.complete_initial_catalog(&owner(1));
        let original = registry.resolve("fixture", "model").unwrap();
        registry
            .update(
                owner(1),
                api_v04::ProviderUpdateParams {
                    provider: provider(),
                    models: vec![model()],
                },
            )
            .unwrap();
        let replacement = registry.resolve("fixture", "model").unwrap();
        assert!(!registry.route_is_active(&original));
        assert!(registry.route_is_active(&replacement));
        assert_ne!(
            original.registration_revision,
            replacement.registration_revision
        );
        registry
            .set_authorization_status(
                &owner(1),
                "fixture",
                ExtensionProviderAuthorizationStatus::Revoked,
            )
            .unwrap();
        registry
            .set_authorization_status(
                &owner(1),
                "fixture",
                ExtensionProviderAuthorizationStatus::Ready,
            )
            .unwrap();
        assert!(!registry.route_is_active(&replacement));
        let authorized = registry.resolve("fixture", "model").unwrap();
        registry.unregister(&owner(1), "fixture").unwrap();
        registry
            .register(owner(1), register_params("fixture", "model"))
            .unwrap();
        assert!(!registry.route_is_active(&authorized));
        assert!(registry.route_is_active(&registry.resolve("fixture", "model").unwrap()));
    }

    #[test]
    fn a_route_continues_through_repeated_crashes_but_not_a_deliberate_reload() {
        let registry = ExtensionProviderRegistry::new();
        let declare = |generation| {
            registry
                .register(owner(generation), register_params("fixture", "model"))
                .unwrap();
            registry.complete_initial_catalog(&owner(generation));
        };
        declare(1);
        let route = registry.resolve("fixture", "model").unwrap();
        for crashed in [1, 2] {
            registry.remove_owner(&owner(crashed));
            registry.record_crash_replacement(&owner(crashed), &owner(crashed + 1));
            assert!(registry.owner_continues(&route, &owner(crashed + 1)));
            assert!(registry
                .crash_successor(&route, &owner(crashed + 1))
                .is_none());
            declare(crashed + 1);
            let successor = registry
                .crash_successor(&route, &owner(crashed + 1))
                .unwrap();
            assert_eq!(successor.lineage, route.lineage);
        }
        // Nothing is recorded for a deliberate reload.
        registry.remove_owner(&owner(3));
        declare(4);
        assert!(!registry.owner_continues(&route, &owner(4)));
        assert!(registry.crash_successor(&route, &owner(4)).is_none());
    }

    #[test]
    fn selected_route_continuity_ignores_unrelated_changes_but_fences_aba_and_owner_retirement() {
        let registry = ExtensionProviderRegistry::new();
        registry
            .register(
                owner(1),
                api_v04::ProviderRegisterParams {
                    provider: provider(),
                    models: vec![model()],
                },
            )
            .unwrap();
        registry.complete_initial_catalog(&owner(1));
        let original = registry.resolve("fixture", "model").unwrap();
        assert!(registry.route_has_continuous_authority(&original));
        let mut other = model();
        other.id = "other".into();
        registry
            .update(
                owner(1),
                api_v04::ProviderUpdateParams {
                    provider: provider(),
                    models: vec![model(), other],
                },
            )
            .unwrap();
        assert!(!registry.route_is_active(&original));
        assert!(registry.route_has_continuous_authority(&original));
        let mut changed = model();
        changed.context_window += 1;
        registry
            .update(
                owner(1),
                api_v04::ProviderUpdateParams {
                    provider: provider(),
                    models: vec![changed],
                },
            )
            .unwrap();
        registry
            .update(
                owner(1),
                api_v04::ProviderUpdateParams {
                    provider: provider(),
                    models: vec![model()],
                },
            )
            .unwrap();
        assert!(!registry.route_has_continuous_authority(&original));
        let restored = registry.resolve("fixture", "model").unwrap();
        registry
            .set_authorization_status(
                &owner(1),
                "fixture",
                ExtensionProviderAuthorizationStatus::Revoked,
            )
            .unwrap();
        registry
            .set_authorization_status(
                &owner(1),
                "fixture",
                ExtensionProviderAuthorizationStatus::Ready,
            )
            .unwrap();
        assert!(!registry.route_has_continuous_authority(&restored));
        let authorized = registry.resolve("fixture", "model").unwrap();
        registry.remove_owner(&owner(1));
        assert!(!registry.route_has_continuous_authority(&authorized));
    }

    #[test]
    fn late_update_and_unregister_apply_immediately_to_resolved_routes() {
        let registry = ExtensionProviderRegistry::new();
        registry
            .register(owner(1), register_params("fixture", "model"))
            .expect("initial registration");
        registry.complete_initial_catalog(&owner(1));
        let original = registry.resolve("fixture", "model").expect("initial route");

        let mut replacement = model();
        replacement.max_output_tokens = 2_048;
        registry
            .update(
                owner(1),
                api_v04::ProviderUpdateParams {
                    provider: provider(),
                    models: vec![replacement],
                },
            )
            .expect("late update");
        assert!(!registry.route_is_active(&original));
        let current = registry.resolve("fixture", "model").expect("late route");
        assert_eq!(current.model.max_output_tokens, 2_048);

        registry
            .unregister(&owner(1), "fixture")
            .expect("late unregister");
        assert!(registry.resolve("fixture", "model").is_none());
        assert!(!registry.route_is_active(&current));
        assert!(registry.recorded_providers().is_empty());
    }

    #[test]
    fn replacement_is_generation_owned_and_stale_cleanup_is_safe() {
        let registry = ExtensionProviderRegistry::new();
        registry
            .register(
                owner(1),
                api_v04::ProviderRegisterParams {
                    provider: provider(),
                    models: vec![model()],
                },
            )
            .expect("initial registration");
        registry.complete_initial_catalog(&owner(1));
        registry
            .update(
                owner(2),
                api_v04::ProviderUpdateParams {
                    provider: provider(),
                    models: vec![model()],
                },
            )
            .expect("newer generation replaces old");
        registry.complete_initial_catalog(&owner(2));
        registry.remove_owner(&owner(1));
        assert_eq!(
            registry.resolve("fixture", "model").unwrap().owner,
            owner(2)
        );
        assert!(matches!(
            registry.update(
                owner(1),
                api_v04::ProviderUpdateParams {
                    provider: provider(),
                    models: vec![model()],
                },
            ),
            Err(ExtensionProviderRegistryError::StaleOwner)
        ));
    }

    #[test]
    fn resolved_routes_are_inactive_after_their_declaration_changes() {
        let registry = ExtensionProviderRegistry::new();
        registry
            .register(
                owner(1),
                api_v04::ProviderRegisterParams {
                    provider: provider(),
                    models: vec![model()],
                },
            )
            .expect("registration");
        registry.complete_initial_catalog(&owner(1));
        let route = registry
            .resolve("fixture", "model")
            .expect("callable route");
        assert!(registry.route_is_active(&route));

        let mut replacement = model();
        replacement.max_output_tokens = 2_048;
        registry
            .update(
                owner(1),
                api_v04::ProviderUpdateParams {
                    provider: provider(),
                    models: vec![replacement],
                },
            )
            .expect("replacement");
        assert!(!registry.route_is_active(&route));

        let current = registry
            .resolve("fixture", "model")
            .expect("replacement route");
        registry
            .unregister(&owner(1), "fixture")
            .expect("unregister");
        assert!(!registry.route_is_active(&current));
    }

    #[test]
    fn startup_wait_requires_complete_initial_batch_and_hides_incomplete_owners() {
        let registry = Arc::new(ExtensionProviderRegistry::new());
        let delayed = Arc::clone(&registry);
        let registration = std::thread::spawn(move || {
            delayed
                .register(
                    owner(1),
                    api_v04::ProviderRegisterParams {
                        provider: provider(),
                        models: vec![model()],
                    },
                )
                .expect("first delayed registration");
            std::thread::sleep(Duration::from_millis(20));
            let mut second_provider = provider();
            second_provider.id = "fixture-second".into();
            delayed
                .register(
                    owner(1),
                    api_v04::ProviderRegisterParams {
                        provider: second_provider,
                        models: vec![model()],
                    },
                )
                .expect("second delayed registration");
            delayed.complete_initial_catalog(&owner(1));
        });
        assert!(registry.wait_for_owners(&[owner(1)], Duration::from_secs(1)));
        registration.join().expect("registration thread");
        let (_, entries) = registry.snapshot();
        assert_eq!(
            entries.len(),
            2,
            "completion exposes the full initial batch"
        );

        let incomplete = ExtensionProviderRegistry::new();
        incomplete
            .register(
                owner(2),
                api_v04::ProviderRegisterParams {
                    provider: provider(),
                    models: vec![model()],
                },
            )
            .expect("incomplete registration");
        let started = Instant::now();
        assert!(!incomplete.wait_for_owners(&[owner(2)], Duration::from_millis(10)));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(incomplete.snapshot().1.is_empty());
        assert!(incomplete.resolve("fixture", "model").is_none());

        let empty = ExtensionProviderRegistry::new();
        empty.complete_initial_catalog(&owner(3));
        assert!(empty.wait_for_owners(&[owner(3)], Duration::from_millis(10)));
        assert!(empty.snapshot().1.is_empty());
    }

    #[test]
    fn unauthenticated_provider_is_callable_but_secret_fields_are_rejected() {
        let registry = ExtensionProviderRegistry::new();
        registry
            .register(
                owner(1),
                api_v04::ProviderRegisterParams {
                    provider: provider(),
                    models: vec![model()],
                },
            )
            .expect("registration");
        registry.complete_initial_catalog(&owner(1));
        assert!(registry.resolve("fixture", "model").is_some());
        let mut authenticated = provider();
        authenticated.auth.kind = "host_credential".into();
        authenticated.auth.subject = Some("fixture".into());
        assert!(registry
            .update(
                owner(1),
                api_v04::ProviderUpdateParams {
                    provider: authenticated,
                    models: vec![model()],
                },
            )
            .is_ok());
        assert!(registry.resolve("fixture", "model").is_none());
    }
}
