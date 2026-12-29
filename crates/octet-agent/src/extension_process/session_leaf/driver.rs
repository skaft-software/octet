//! Host-created causal route to the sole actively-polled Session writer.
//!
//! This is native execution-local data, never a JSON authority or a frontend
//! dispatcher. Only the owning tool pump constructs it; composition propagates
//! that exact route to nested hooks without extending composition eligibility.
use super::*;
use crate::session_leaf::SessionLeafConsumer;
use std::future::Future;
use std::pin::Pin;

#[derive(Clone)]
pub(crate) struct SessionDriverRoute {
    owner: String,
    sender: mpsc::Sender<DriverRequest>,
}

pub(crate) struct DriverRequest {
    process: ExtensionProcess,
    reply: oneshot::Sender<Result<LinkedSessionInvocation, String>>,
}

pub(crate) struct SessionDriver {
    owner: String,
    session_id: String,
    receiver: mpsc::Receiver<DriverRequest>,
    activations: Vec<DriverActivation>,
}

struct DriverActivation {
    consumer: SessionLeafConsumer,
    binding: SessionLeafBinding,
    lease: SessionLeafProcessLease,
}

pub(crate) enum DriverEvent {
    Prepare(DriverRequest),
    Append(usize),
}

pub(crate) struct LinkedSessionInvocation {
    session_id: String,
    process: ExtensionProcess,
    connection: Arc<ProcessConnection>,
    bound: Arc<BoundLeaf>,
    snapshot: InvocationSnapshot,
}

impl SessionDriverRoute {
    /// A process that has left is reported as closed, like any other request to
    /// it, so that a hook is skipped and never refuses somebody else's tool.
    pub(crate) async fn prepare(
        &self,
        process: &ExtensionProcess,
        owner: &str,
    ) -> Result<LinkedSessionInvocation, ExtensionRuntimeError> {
        self.request(process, owner).await.map_err(|detail| {
            if read_std_lock(&process.inner.connection).left() {
                ExtensionRuntimeError::Closed("extension process is not running".into())
            } else {
                ExtensionRuntimeError::Protocol(detail)
            }
        })
    }

    async fn request(
        &self,
        process: &ExtensionProcess,
        owner: &str,
    ) -> Result<LinkedSessionInvocation, String> {
        if owner != self.owner {
            return Err("session driver owner changed".into());
        }
        let (reply, result) = oneshot::channel();
        self.sender
            .try_send(DriverRequest {
                process: process.clone(),
                reply,
            })
            .map_err(|_| "session driver unavailable or saturated".to_owned())?;
        result
            .await
            .map_err(|_| "session driver unavailable".to_owned())?
    }
}

impl SessionDriver {
    pub(crate) fn new(owner: String, session_id: String) -> (Self, SessionDriverRoute) {
        let (sender, receiver) = mpsc::channel(64);
        (
            Self {
                owner: owner.clone(),
                session_id,
                receiver,
                activations: Vec::new(),
            },
            SessionDriverRoute { owner, sender },
        )
    }

    pub(crate) async fn next(&mut self) -> DriverEvent {
        let readiness: Vec<Pin<Box<dyn Future<Output = usize> + Send>>> = self
            .activations
            .iter()
            .enumerate()
            .map(|(index, active)| {
                let ready = active.consumer.ready();
                Box::pin(async move {
                    let _ = ready.await;
                    index
                }) as _
            })
            .collect();
        tokio::select! {
            request = self.receiver.recv() => match request {
                Some(request) => DriverEvent::Prepare(request),
                None => std::future::pending().await,
            },
            index = async {
                if readiness.is_empty() { std::future::pending().await }
                else { futures_util::future::select_all(readiness).await.0 }
            } => DriverEvent::Append(index),
        }
    }

    pub(crate) fn service(
        &mut self,
        event: DriverEvent,
        session: &mut crate::Session,
    ) -> Result<(), String> {
        if session.resource_owner_key() != self.owner {
            return Err("session driver owner changed".into());
        }
        match event {
            DriverEvent::Prepare(request) => {
                if request.reply.is_closed() {
                    return Ok(());
                }
                let result = self.prepare(&request.process, session);
                // A cancelled request cannot retain authority: its returned
                // invocation is dropped, and the driver still owns the consumer.
                let _ = request.reply.send(result);
                Ok(())
            }
            DriverEvent::Append(index) => {
                let active = &mut self.activations[index];
                let current = active
                    .lease
                    .process
                    .current_context_for_resource_owner(self.owner.clone());
                let refused = if current.resource_owner.as_ref() != Some(&active.binding.owner) {
                    active.consumer.revoker().revoke();
                    "session driver process authority changed"
                } else {
                    match consume_process_append(
                        &active.lease.process,
                        &mut active.consumer,
                        session,
                        &active.binding,
                    ) {
                        Ok(true) => return Ok(()),
                        _ => "session driver append unavailable",
                    }
                };
                // A process that crashed or is being replaced takes only its own
                // activation with it. The tool being driven may belong to octet
                // or another extension, and a tool of this one ends by itself.
                if active.lease.connection.left() {
                    drop(self.activations.swap_remove(index));
                    return Ok(());
                }
                Err(refused.into())
            }
        }
    }

    fn prepare(
        &mut self,
        process: &ExtensionProcess,
        session: &crate::Session,
    ) -> Result<LinkedSessionInvocation, String> {
        let connection = read_std_lock(&process.inner.connection).clone();
        if !owner_routes_enabled(&read_std_lock(&connection.protocol)) {
            return Err("session driver routed profile unavailable".into());
        }
        let index = self.activations.iter().position(|active| {
            Arc::ptr_eq(&active.lease.process.inner, &process.inner)
                && Arc::ptr_eq(&active.lease.connection, &connection)
        });
        let index = if let Some(index) = index {
            index
        } else {
            if self.activations.len() >= 64 {
                return Err("session driver activation quota exceeded".into());
            }
            static NEXT_ACTIVATION: AtomicU64 = AtomicU64::new(1);
            let epoch = NEXT_ACTIVATION.fetch_add(1, Ordering::Relaxed);
            let owner = ExtensionResourceOwner {
                session_id: self.owner.clone(),
                extension_instance_id: process.inner.instance_id.clone(),
                process_generation: connection.generation,
            };
            let binding = SessionLeafBinding {
                activation_epoch: epoch,
                owner,
                namespace: process.descriptor().manifest.name.clone(),
                operation_id: format!("tool-driver:{epoch}"),
            };
            let (consumer, producer, grant) = SessionLeafConsumer::new(session, binding.clone())
                .map_err(|_| "session driver authority unavailable")?;
            let lease = process
                .bind_session_leaf(producer, consumer.revoker(), grant)
                .map_err(|_| "session driver activation unavailable")?;
            self.activations.push(DriverActivation {
                consumer,
                binding,
                lease,
            });
            self.activations.len() - 1
        };
        let active = &mut self.activations[index];
        // Host composition journal receipts may advance the sole writer between
        // callbacks. Refresh from that exact writer, never caller JSON. Prior
        // head-bound grants remain unusable once its native head has advanced.
        if lock_std_mutex(&active.lease.bound.current_grant)
            .as_ref()
            .and_then(|grant| grant.expected_head.as_deref())
            != session.head_ref().map(|id| id.0.as_str())
        {
            let grant = active
                .consumer
                .issue_grant(session)
                .map_err(|_| "session driver successor unavailable")?;
            *lock_std_mutex(&active.lease.bound.current_grant) =
                Some(SessionLeafGrantSnapshot::from(&grant));
        }
        // Capture a fresh complete immutable invocation view from the sole
        // writer. Parent and nested callbacks share the committed grant chain,
        // not a head/count heuristic or a second writer.
        let current = lock_std_mutex(&active.lease.bound.current_grant)
            .clone()
            .ok_or("session driver successor unavailable")?;
        let snapshot =
            InvocationSnapshot::capture(&connection, session, &active.binding.namespace, &current)
                .map_err(|_| "session driver snapshot unavailable")?;
        if let InvocationSnapshot::Chunked(view) = &snapshot {
            active
                .lease
                .bound
                .view_revision
                .store(view.descriptor.view_revision, Ordering::Release);
        }
        Ok(LinkedSessionInvocation {
            session_id: self.session_id.clone(),
            process: process.clone(),
            connection,
            bound: Arc::clone(&active.lease.bound),
            snapshot,
        })
    }

    pub(crate) async fn drive<F: Future>(
        &mut self,
        future: F,
        session: &mut crate::Session,
        cancellation: &CancellationToken,
    ) -> Result<F::Output, String> {
        tokio::pin!(future);
        loop {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Err("session driver cancelled".into()),
                _ = session.run_append_ready() => { session.service_run_append(); },
                event = self.next() => self.service(event, session)?,
                result = &mut future => return Ok(result),
            }
        }
    }
}

impl LinkedSessionInvocation {
    /// Present this operation's single-use grant on the `tool/call` that runs
    /// under the same causal driver. `before_tool_call` already ran under this
    /// lease, so the connection has a bound leaf and the host refuses any
    /// append that does not carry exactly its grant. Same authority checks as
    /// `run_hook`, plus the connection the request is about to use: a grant
    /// minted for another process generation is never forwarded. The returned
    /// guard keeps the prepared history staged until the request settles.
    pub(in crate::extension_process) fn attach_to_tool_call(
        &self,
        connection: &Arc<ProcessConnection>,
        owner: Option<&ExtensionResourceOwner>,
        params: &mut serde_json::Value,
    ) -> Result<Option<transport::Staged>, ExtensionRuntimeError> {
        if !Arc::ptr_eq(&self.connection, connection)
            || owner != Some(&self.bound.snapshot.owner)
            || !lock_std_mutex(&self.connection.session_leaf.bound)
                .get(&self.bound.snapshot.owner)
                .is_some_and(|bound| Arc::ptr_eq(bound, &self.bound))
        {
            return Err(ExtensionRuntimeError::Protocol(
                "linked session tool authority unavailable".into(),
            ));
        }
        let current = lock_std_mutex(&self.bound.current_grant)
            .clone()
            .ok_or_else(|| {
                ExtensionRuntimeError::Protocol("linked session grant unavailable".into())
            })?;
        params["session_leaf"] = serde_json::to_value(current).map_err(|_| {
            ExtensionRuntimeError::Protocol("linked session grant unavailable".into())
        })?;
        params["context"]["host"]["session_id"] = self.session_id.clone().into();
        self.snapshot.attach(&self.connection, params)
    }

    pub(crate) async fn run_hook(
        self,
        hook: ExtensionHook,
        payload: serde_json::Value,
        mut context: ExtensionExecutionContext,
    ) -> Result<ExtensionHookOutput, ExtensionRuntimeError> {
        // The shared process's idle facts describe the frontend, not this
        // invocation. Pi's runner owns its sessionManager per session
        // (packages/coding-agent/src/core/extensions/runner.ts:884-920).
        context.host.session_id = Some(self.session_id.clone());
        if context.resource_owner.as_ref() != Some(&self.bound.snapshot.owner)
            || !self.process.inner.contributions.hooks.contains(&hook)
            || !lock_std_mutex(&self.connection.session_leaf.bound)
                .get(&self.bound.snapshot.owner)
                .is_some_and(|bound| Arc::ptr_eq(bound, &self.bound))
        {
            return Err(ExtensionRuntimeError::Protocol(
                "linked session hook authority unavailable".into(),
            ));
        }
        let current = lock_std_mutex(&self.bound.current_grant)
            .clone()
            .ok_or_else(|| {
                ExtensionRuntimeError::Protocol("linked session grant unavailable".into())
            })?;
        let mut params = serde_json::to_value(HookRequest {
            hook,
            payload,
            context,
        })
        .map_err(|_| {
            ExtensionRuntimeError::Protocol("linked session payload unavailable".into())
        })?;
        params["session_leaf"] = serde_json::to_value(current).map_err(|_| {
            ExtensionRuntimeError::Protocol("linked session grant unavailable".into())
        })?;
        let _staged = self.snapshot.attach(&self.connection, &mut params)?;
        self.process
            .request_typed_on_connection(
                self.connection,
                methods::HOOK_RUN,
                &params,
                Some(self.bound.snapshot.owner.clone()),
            )
            .await
    }
}
