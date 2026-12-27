use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use salvo::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use crate::identity::Verifier;
use crate::store::{RegisterDevice, Store};
use crate::{Error, Result};

pub fn validate_native_request(req: &Request, public: &Url) -> Result<()> {
    let hosts = req.headers().get_all("host").iter().collect::<Vec<_>>();
    let expected = &public[url::Position::BeforeHost..url::Position::AfterPort];
    if hosts.len() != 1
        || hosts[0].to_str().ok() != Some(expected)
        || req.headers().contains_key("origin")
        || req.headers().contains_key("cookie")
        || req.headers().get_all("authorization").iter().count() > 1
    {
        return Err(Error::Unauthorized("native_origin_required"));
    }
    Ok(())
}

#[derive(Clone)]
pub struct App {
    pub store: Store,
    verifier: Verifier,
    public: Url,
    issuer: Url,
    server_name: String,
    startup_ready: Arc<AtomicBool>,
    workers: crate::worker_runtime::WorkerRuntime,
    matrix_client: Option<crate::matrix_client::MatrixClient>,
    domain: Option<(crate::domain::DomainStore, crate::gateway::Gateway)>,
    transport: Option<crate::transport::TransportStore>,
    management: Option<crate::management_types::ManagementPolicy>,
    board_enabled: bool,
    /// GitFab orchestrator: the signed journal and the stage timeout.
    gitfab: Option<(Arc<crate::orchestrator::Recorder>, i64)>,
    gitfab_git: Option<Arc<crate::orchestrator_git::GitHosts>>,
    gitfab_team: Option<Arc<crate::orchestrator_team::Team>>,
    gitfab_board: Option<Arc<String>>,
    pasion_queue_healthy: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    readiness_checks: Vec<(&'static str, crate::readiness::DependencyCheck)>,
}
impl App {
    pub fn new(
        store: Store,
        verifier: Verifier,
        public: Url,
        issuer: Url,
        server_name: String,
    ) -> Self {
        let database = store.clone();
        Self {
            store,
            verifier,
            public,
            issuer,
            server_name,
            startup_ready: Arc::new(AtomicBool::new(true)),
            workers: Default::default(),
            matrix_client: None,
            domain: None,
            transport: None,
            management: None,
            board_enabled: true,
            gitfab: None,
            gitfab_git: None,
            gitfab_team: None,
            gitfab_board: None,
            pasion_queue_healthy: None,
            readiness_checks: vec![(
                "database",
                Arc::new(move || {
                    let database = database.clone();
                    Box::pin(async move { database.ping().await })
                }),
            )],
        }
    }
    pub fn with_management(mut self, policy: crate::management_types::ManagementPolicy) -> Self {
        if let Some((domain, _)) = &self.domain {
            domain.set_pool_grant_succession(policy.pool_grant_succession());
            domain.set_shared_demand_reoffers(policy.shared_demand_reoffers());
        }
        self.management = Some(policy);
        self
    }
    pub fn with_matrix_client(mut self, matrix: crate::matrix_client::MatrixClient) -> Self {
        self.startup_ready.store(false, Ordering::Release);
        self.matrix_client = Some(matrix);
        self
    }
    pub fn with_domain(
        mut self,
        domain: crate::domain::DomainStore,
        gateway: crate::gateway::Gateway,
    ) -> Self {
        self.domain = Some((domain, gateway));
        self
    }
    /// Existing configurations can use the feature without new Cloud inputs.
    pub fn with_project_board_enabled(mut self, enabled: bool) -> Self {
        self.board_enabled = enabled;
        self
    }
    /// Another dependency `/readyz` requires once startup is confirmed.
    pub fn with_readiness_check(
        mut self,
        name: &'static str,
        check: crate::readiness::DependencyCheck,
    ) -> Self {
        self.readiness_checks.push((name, check));
        self
    }
    pub fn with_transport(mut self, transport: crate::transport::TransportStore) -> Self {
        self.transport = Some(transport);
        self
    }
    pub fn start_delivery(
        &self,
        inbox: crate::appservice::Inbox,
    ) -> Option<tokio::task::JoinHandle<()>> {
        Some(crate::workers::start_shared_controlled(
            inbox,
            self.transport.clone()?,
            self.domain.as_ref()?.1.clone(),
            self.matrix_client.clone()?,
            self.management
                .clone()
                .filter(|p| p.shared_execution())
                .map(|p| (self.domain.as_ref().unwrap().0.clone(), p)),
            self.workers.clone(),
        ))
    }
    /// Runs GitFab workflows when a journal is configured.
    pub fn with_gitfab_orchestrator(
        mut self,
        recorder: crate::orchestrator::Recorder,
        stage_timeout_ms: Option<i64>,
    ) -> Self {
        let timeout = stage_timeout_ms.unwrap_or(crate::orchestrator::DEFAULT_STAGE_TIMEOUT_MS);
        self.gitfab = Some((Arc::new(recorder), timeout));
        // `/gitfab` Room messages go to the orchestrator only where it runs.
        self.transport = self.transport.take().map(|t| t.with_gitfab_commands(true));
        self
    }
    /// Lets the orchestrator open Pull Requests and publish Releases on these hosts.
    pub fn with_gitfab_git(mut self, hosts: crate::orchestrator_git::GitHosts) -> Self {
        self.gitfab_git = Some(Arc::new(hosts));
        self
    }
    /// Holds Plans to this fixed Agent team: every Module needs only what the Implementer declares.
    pub fn with_gitfab_team(mut self, team: crate::orchestrator_team::Team) -> Self {
        self.gitfab_team = Some(Arc::new(team));
        self
    }
    /// Serves Agent status to the GitFab board with this read-only token.
    pub fn with_gitfab_board_token(mut self, token: String) -> Self {
        self.gitfab_board = Some(Arc::new(token));
        self
    }
    /// `GET /hagency/gitfab/v1/agents`, when the orchestrator and a board token are configured.
    pub fn gitfab_board_router(&self) -> Option<Router> {
        Some(Router::with_path("hagency/gitfab/v1/agents").get(
            crate::orchestrator_status::BoardStatus {
                transport: self.transport.clone()?,
                token: self.gitfab_board.clone()?,
            },
        ))
    }
    pub fn start_orchestrator(&self) -> Option<tokio::task::JoinHandle<()>> {
        let (recorder, timeout) = self.gitfab.clone()?;
        Some(crate::orchestrator::start_controlled(
            self.transport.clone()?,
            self.domain.as_ref()?.1.clone(),
            self.matrix_client.clone()?,
            self.management
                .clone()
                .filter(|p| p.shared_execution())
                .map(|p| (self.domain.as_ref().unwrap().0.clone(), p)),
            recorder,
            timeout,
            self.gitfab_git.clone(),
            self.gitfab_team.clone(),
            self.workers.clone(),
        ))
    }
    pub fn start_cleanup(&self) -> Option<tokio::task::JoinHandle<()>> {
        let (domain, gateway) = self.domain.as_ref()?;
        Some(crate::workers::start_cleanup_controlled(
            domain.clone(),
            gateway.clone(),
            self.matrix_client.clone()?,
            self.management.clone(),
            self.workers.clone(),
        ))
    }
    pub fn worker_runtime(&self) -> crate::worker_runtime::WorkerRuntime {
        self.workers.clone()
    }
    pub fn with_pasion_queue_health(
        mut self,
        check: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        self.pasion_queue_healthy = Some(Arc::new(check));
        self
    }
    pub fn worker_health_router(&self) -> Router {
        Router::with_path("workers-healthz").get(WorkerHealth {
            startup: self.startup_ready.clone(),
            workers: self.workers.clone(),
            pasion_queue_healthy: self.pasion_queue_healthy.clone(),
        })
    }
    pub fn router(&self) -> Router {
        let upload = |path| {
            Router::with_path(path)
                .hoop(salvo::size_limiter::max_size(
                    crate::api_project_board::UPLOAD_BODY_LIMIT as u64,
                ))
                .goal(self.clone())
        };
        Router::new()
            .push(upload(
                "hagency/api/v1/projects/{project}/tasks/{task}/attachments",
            ))
            .push(upload(
                "hagency/api/v1/projects/{project}/boards/{board}/tasks/{task}/attachments",
            ))
            .push(
                Router::with_path("hagency/api/v1/{**path}")
                    .hoop(salvo::size_limiter::max_size(131072))
                    .goal(self.clone()),
            )
    }
    pub fn readiness_router(&self) -> Router {
        Router::with_path("readyz").get(crate::readiness::Readiness::new(
            self.startup_ready.clone(),
            self.readiness_checks.clone(),
            crate::readiness::CACHE_TTL,
            crate::readiness::CHECK_TIMEOUT,
        ))
    }
    pub fn startup_ready(&self) -> bool {
        self.startup_ready.load(Ordering::Acquire)
    }
    pub fn start_matrix_readiness(
        &self,
        inbox: crate::appservice::Inbox,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let matrix = self.matrix_client.clone()?;
        let ready = self.startup_ready.clone();
        Some(tokio::spawn(async move {
            let transaction = format!("readiness_{}", crate::secret_token());
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                let result = async {
                    matrix.ensure_service().await?;
                    let room = match inbox.probe_room().await? {
                        Some(room) => room,
                        None => {
                            let room = matrix.create_probe_room().await?;
                            inbox.retain_probe_room(&room).await?;
                            inbox
                                .probe_room()
                                .await?
                                .ok_or(Error::Unavailable("readiness_unavailable"))?
                        }
                    };
                    let event = matrix.send_probe(&room, &transaction).await?;
                    for _ in 0..30 {
                        if inbox.observed_event(&event).await? {
                            return Ok::<(), Error>(());
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                    Err(Error::Unavailable("appservice_roundtrip_unconfirmed"))
                }
                .await;
                if result.is_ok() {
                    ready.store(true, Ordering::Release);
                    return;
                }
            }
        }))
    }
    async fn accept_service_invitation(
        &self,
        gateway: &crate::gateway::Gateway,
        room: &str,
    ) -> Result<()> {
        if gateway.service_invited(room).await?
            && let Some(matrix) = &self.matrix_client
        {
            matrix.join_invited_service(room).await?;
        }
        Ok(())
    }
    async fn provision_creation(
        &self,
        _domain: &crate::domain::DomainStore,
        _gateway: &crate::gateway::Gateway,
        _p: &crate::store::Principal,
        creation: crate::domain::AgentBinding,
        _space: &str,
    ) -> Result<Value> {
        // The committed binding is the durable command. Only the reconciler
        // performs Matrix joins, so HTTP cancellation never drops the intent.
        Ok(
            json!({"commandState":if creation.binding.state=="active"{"active"}else{"pending"},"creation":creation,"pendingReason":null}),
        )
    }
    /// The device holding a personal Agent's live lease receives a token for the
    /// Agent's dedicated Matrix device, so it can decrypt and encrypt locally in
    /// encrypted Rooms; it can also revoke that device. The device ID is derived
    /// from the Agent and executing device generation, so reissuing rotates the
    /// token of the same device and its crypto store stays valid.
    async fn e2ee_device(
        &self,
        t: &crate::transport::TransportStore,
        p: &crate::store::Principal,
        path: &str,
        req: &mut Request,
    ) -> Result<Value> {
        if req.method() != salvo::http::Method::POST {
            return Err(Error::Invalid("unsupported_operation"));
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Input {
            lease: crate::transport::LeaseRef,
        }
        let input: Input = req
            .parse_json()
            .await
            .map_err(|_| Error::Invalid("invalid_arguments"))?;
        let (Some(device), Some(generation)) = (p.device_id.as_deref(), p.device_generation) else {
            return Err(Error::Unauthorized("device_authorization_required"));
        };
        let matrix = self
            .matrix_client
            .as_ref()
            .ok_or(Error::Unavailable("matrix_unavailable"))?;
        let puppet = t.leased_puppet(p, &input.lease, now_ms()).await?;
        let digest = crate::hash(&format!("{}:{device}:{generation}", input.lease.agent_id));
        let matrix_device = format!("HAGE2EE{}", digest[..16].to_ascii_uppercase());
        match path {
            "/hagency/api/v1/execution/e2ee-device" => {
                let (matrix_device, token) = t
                    .issue_matrix_device(p, &input.lease, &puppet, &matrix_device, matrix)
                    .await?;
                Ok(
                    json!({"userId":puppet,"deviceId":matrix_device,"accessToken":token,"homeserver":self.public}),
                )
            }
            "/hagency/api/v1/execution/e2ee-device/revoke" => {
                let matrix_device = t
                    .revoke_current_matrix_device(p, &input.lease, &puppet, &matrix_device, matrix)
                    .await?;
                Ok(json!({"revoked":true,"deviceId":matrix_device}))
            }
            _ => Err(Error::Invalid("unsupported_operation")),
        }
    }
    // Desktop uses this capability before creating an encrypted pool room.
    // The executor obtains device keys through the budget-demand worker.
    fn shared_encryption_available(&self) -> bool {
        self.domain.is_some()
            && self.transport.is_some()
            && self.matrix_client.is_some()
            && self.management.as_ref().is_some_and(|policy| {
                policy.shared_automatic_delivery() && policy.shared_budget_execution()
            })
    }

    async fn call(&self, req: &mut Request) -> Result<Value> {
        validate_native_request(req, &self.public)?;
        // Proxies may add X-Forwarded-Host. Ignore it: only the actual Host
        // above can establish the configured public authority.
        let path = req.uri().path().to_owned();
        let method = req.method().clone();
        if path == "/hagency/api/v1/readiness" && method == salvo::http::Method::GET {
            return Ok(json!({"startupRoundtripConfirmed":self.startup_ready()}));
        }
        if path == "/hagency/api/v1/discovery" && method == salvo::http::Method::GET {
            let mut capabilities = vec![
                "pasion-oauth",
                "owner-agent-appservice-v1",
                "projects-matrix-spaces-v1",
                "device-execution-v1",
                "execution-history-v1",
                "global-agent-identity-v2",
                "execution-device-v1",
                "owner-direct-v1",
                "agent-e2ee-device-v1",
            ];
            if self.shared_encryption_available() {
                capabilities.push(crate::management_types::SHARED_AGENT_E2EE);
            }
            capabilities.extend([
                "processing-reaction-v1",
                "execution-configuration-v1",
                "shared-durable-demand-v1",
            ]);
            if self
                .management
                .as_ref()
                .is_some_and(|p| p.shared_demand_retries())
            {
                capabilities.push("shared-demand-retry-v1");
            }
            // A retry may also be asked for with the evidence that a process
            // stopped before a turn began for the event. Its own switch: off,
            // v1 retries stay.
            if self
                .management
                .as_ref()
                .is_some_and(|p| p.shared_demand_reoffers())
            {
                capabilities.push("shared-demand-retry-v2");
            }
            capabilities.extend([
                "shared-native-context-v3",
                "managed-agent-budget-delta-v1",
                "shared-budget-execution-v1",
                "shared-claude-execution-v1",
                "shared-octos-execution-v1",
                "shared-antigravity-execution-v1",
                "agent-settlement-v1",
                // An offer may name its provider account (`accountKey`).
                "contribution-account-v1",
            ]);
            capabilities.extend(
                (self.board_enabled && self.domain.is_some())
                    .then_some(crate::project_board::CAPABILITY)
                    .into_iter()
                    .chain(
                        self.domain
                            .is_some()
                            .then_some(crate::domain::PROJECT_FOLDER_CAPABILITY),
                    ),
            );
            return Ok(
                json!({"product":"hagency-server","version":env!("CARGO_PKG_VERSION"),
                "capabilities":capabilities,
                "managementProtocol":self.management.as_ref().map(|_|crate::management_types::PROTOCOL),
                "protocolVersion":3,"serverName":self.server_name,"homeserver":self.public,
                "serviceMxid":format!("@_hagency_service:{}",self.server_name),"issuer":self.issuer,"authorizationEndpoint":self.issuer.join("authorize").unwrap(),
                "tokenEndpoint":self.issuer.join("oauth2/token").unwrap(),
                "registrationEndpoint":self.issuer.join("oauth2/registration").unwrap(),"authorizationWindowMs":30000}),
            );
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Proof {
            access_token: String,
        }
        let now = now_ms();
        if path == "/hagency/api/v1/sessions/pasion" && method == salvo::http::Method::POST {
            let body: Proof = req
                .parse_json()
                .await
                .map_err(|_| Error::Invalid("invalid_arguments"))?;
            let started = std::time::Instant::now();
            let window = self.verifier.window_for(requested_window(req));
            let activity_window = activity_window(req, window);
            let identity = self
                .verifier
                .verify_within(&body.access_token, now_ms(), window)
                .await?;
            tracing::debug!(
                stage = "session_create_store",
                elapsed_ms = started.elapsed().as_millis() as u64,
                "OAuth proof verified; creating owner session"
            );
            let grant = self
                .store
                .sign_in_with_window(identity, activity_window, now_ms())
                .await?;
            tracing::debug!(
                stage = "session_create_store",
                elapsed_ms = started.elapsed().as_millis() as u64,
                "Owner session created"
            );
            return serde_json::to_value(grant).map_err(|_| Error::Unavailable("encoding_failed"));
        }
        let credential = req
            .headers()
            .get("authorization")
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "))
            .ok_or(Error::Unauthorized("authentication_required"))?
            .to_owned();
        if path == "/hagency/api/v1/sessions/current/renew" && method == salvo::http::Method::POST {
            let body: Proof = req
                .parse_json()
                .await
                .map_err(|_| Error::Invalid("invalid_arguments"))?;
            let started = std::time::Instant::now();
            let window = self.verifier.window_for(requested_window(req));
            let activity_window = activity_window(req, window);
            let identity = self
                .verifier
                .verify_within(&body.access_token, now_ms(), window)
                .await?;
            tracing::debug!(
                stage = "session_renew_store",
                elapsed_ms = started.elapsed().as_millis() as u64,
                "OAuth proof verified; renewing owner session"
            );
            let until = self
                .store
                .renew_with_window(&credential, identity, activity_window, now)
                .await?;
            tracing::debug!(
                stage = "session_renew_store",
                elapsed_ms = started.elapsed().as_millis() as u64,
                "Owner session renewed"
            );
            // The server's time on the clock that counted the end, read after
            // it (design rule 5): a host counts the end from its request with
            // it, also behind a proxy that drops the `Date` header.
            return Ok(json!({"validUntilMs":until,"observedAtMs":now_ms()}));
        }
        if path == "/hagency/api/v1/sessions/current" && method == salvo::http::Method::DELETE {
            self.store.sign_out(&credential).await?;
            return Ok(json!({"signedOut":true}));
        }
        if path == "/hagency/api/v1/identity" && method == salvo::http::Method::GET {
            let p = self.store.authenticate(&credential, now, false).await?;
            return Ok(
                json!({"userId":p.user_id,"mxid":p.mxid,"subject":p.subject,"clientId":p.client_id,"validUntilMs":p.valid_until_ms,"issuer":self.issuer,"observedAtMs":now_ms()}),
            );
        }
        if path == "/hagency/api/v1/devices/current" && method == salvo::http::Method::GET {
            if req.uri().query().is_some() {
                return Err(Error::Invalid("invalid_arguments"));
            }
            let before = self.store.authenticate(&credential, now_ms(), true).await?;
            // Loading a saved credential is not proof of its current generation.
            // Recheck the original device immediately before returning its
            // finite, observation-only identity. No registration or mutation.
            let current = self.store.authenticate(&credential, now_ms(), true).await?;
            if before.user_id != current.user_id
                || before.session_id != current.session_id
                || before.device_id != current.device_id
                || before.device_generation != current.device_generation
            {
                return Err(Error::Unauthorized("authorization_expired"));
            }
            let device_id = current
                .device_id
                .ok_or(Error::Unauthorized("device_required"))?;
            let generation = current
                .device_generation
                .ok_or(Error::Unauthorized("device_required"))?;
            return Ok(
                json!({"userId":current.user_id,"mxid":current.mxid,"subject":current.subject,
                "clientId":current.client_id,"issuer":self.issuer,"deviceId":device_id,
                "generation":generation,"validUntilMs":current.valid_until_ms}),
            );
        }
        if path == "/hagency/api/v1/devices" && method == salvo::http::Method::POST {
            let body: RegisterDevice = req
                .parse_json()
                .await
                .map_err(|_| Error::Invalid("invalid_arguments"))?;
            return serde_json::to_value(
                self.store
                    .register_device(&credential, body, now_ms())
                    .await?,
            )
            .map_err(|_| Error::Unavailable("encoding_failed"));
        }
        if let Some(id) = path.strip_prefix("/hagency/api/v1/devices/")
            && method == salvo::http::Method::DELETE
        {
            self.store.revoke_device(&credential, id, now).await?;
            return Ok(json!({"revoked":true}));
        }
        if path.starts_with("/hagency/api/v1/execution/") {
            let principal = self.store.authenticate(&credential, now_ms(), true).await?;
            let transport = self
                .transport
                .as_ref()
                .ok_or(Error::Unavailable("transport_unavailable"))?;
            let gateway = &self
                .domain
                .as_ref()
                .ok_or(Error::Unavailable("domain_unavailable"))?
                .1;
            if path.starts_with("/hagency/api/v1/execution/e2ee-device") {
                return self.e2ee_device(transport, &principal, &path, req).await;
            }
            return crate::api_transport::call(
                transport,
                gateway,
                &principal,
                self.matrix_client.as_ref(),
                req,
            )
            .await;
        }
        if let Some(domain) = &self.domain
            && let Some(value) = Box::pin(crate::api_management::call(
                req,
                &self.store,
                domain,
                self.management.as_ref(),
                &credential,
                self.matrix_client.as_ref(),
                self.shared_encryption_available(),
            ))
            .await?
        {
            return Ok(value);
        }
        if let Some((domain, _)) = &self.domain
            && let Some(value) =
                crate::api_configuration::call(req, &self.store, domain, &credential).await?
        {
            return Ok(value);
        }
        if crate::api_gitfab::matches(&path) {
            let (Some((domain, gateway)), Some(transport), Some(matrix), Some((recorder, timeout))) = (
                &self.domain,
                &self.transport,
                &self.matrix_client,
                &self.gitfab,
            ) else {
                return Err(Error::NotFound("gitfab_unsupported"));
            };
            let gitfab = crate::api_gitfab::Gitfab {
                store: &self.store,
                domain,
                gateway,
                transport,
                matrix,
                recorder,
                stage_timeout_ms: *timeout,
                team: self.gitfab_team.as_deref(),
                git: self.gitfab_git.as_deref(),
                shared: self
                    .management
                    .as_ref()
                    .filter(|p| p.shared_execution())
                    .map(|p| (domain, p)),
            };
            if let Some(value) = Box::pin(gitfab.call(req, &credential)).await? {
                return Ok(value);
            }
        }
        if !self.board_enabled && crate::api_project_board::matches(&path) {
            return Err(Error::NotFound("board_unsupported"));
        }
        if self.board_enabled
            && let Some((domain, gateway)) = &self.domain
            && let Some(value) =
                crate::api_project_board::call(req, &self.store, domain, gateway, &credential)
                    .await?
        {
            return Ok(value);
        }
        if path == "/hagency/api/v1/room-project-folder"
            && method == salvo::http::Method::GET
            && let Some((domain, _)) = &self.domain
        {
            // A hosting daemon asks with its execution device bearer, the one it
            // uses for shared execution; an owner may use the user session. The
            // caller is that credential's user either way.
            let principal = match self.store.authenticate(&credential, now_ms(), true).await {
                Err(Error::Unauthorized(_)) => {
                    self.store
                        .authenticate(&credential, now_ms(), false)
                        .await?
                }
                principal => principal?,
            };
            let room = room_query(req)?;
            return Ok(
                json!({"projectFolder":domain.room_project_folder(&principal,&room,now_ms()).await?}),
            );
        }
        let device_management = (path == "/hagency/api/v1/agents"
            && method == salvo::http::Method::POST)
            || (path.ends_with("/execution-device") && method == salvo::http::Method::PUT);
        let principal = self
            .store
            .authenticate(&credential, now, device_management)
            .await?;
        if let Some((domain, gateway)) = &self.domain {
            if path == "/hagency/api/v1/room-agents" && method == salvo::http::Method::GET {
                return Ok(json!({"agents":domain.room_agents(&principal,now).await?}));
            }
            if path == "/hagency/api/v1/agents" && method == salvo::http::Method::GET {
                return Ok(json!({"agents":domain.agents(&principal,now).await?}));
            }
            if path == "/hagency/api/v1/projects" && method == salvo::http::Method::GET {
                let projects = joined_project_views(
                    gateway,
                    domain.projects(&principal, now).await?,
                    &principal.mxid,
                )
                .await?;
                self.store
                    .authenticate(&credential, now_ms(), false)
                    .await?;
                return Ok(json!({"projects":projects}));
            }
            if path == "/hagency/api/v1/projects/adopt" && method == salvo::http::Method::POST {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Adopt {
                    space_id: String,
                    #[serde(default)]
                    project_folder: Option<String>,
                }
                let body: Adopt = req
                    .parse_json()
                    .await
                    .map_err(|_| Error::Invalid("invalid_arguments"))?;
                if let Some(folder) = &body.project_folder {
                    crate::domain::validate_project_folder(folder)?;
                }
                let facts = gateway.admin(&body.space_id, &principal.mxid, None).await?;
                let (project, folder) = domain
                    .adopt_project(
                        &principal,
                        &body.space_id,
                        body.project_folder.as_deref(),
                        &facts,
                        now_ms(),
                    )
                    .await?;
                // Without the opt-in field the reply keeps its original shape.
                return Ok(match folder {
                    Some(folder) => json!({"project":project,"projectFolder":folder}),
                    None => json!({"project":project}),
                });
            }
            if path == "/hagency/api/v1/devices" && method == salvo::http::Method::GET {
                return Ok(json!({"devices":domain.owner_devices(&principal,now_ms()).await?}));
            }
            if path == "/hagency/api/v1/agents" && method == salvo::http::Method::POST {
                if !self.startup_ready() {
                    return Err(Error::Unavailable("appservice_startup_not_ready"));
                }
                let body: crate::domain::CreateAgent = req
                    .parse_json()
                    .await
                    .map_err(|_| Error::Invalid("invalid_arguments"))?;
                let principal = self.store.authenticate(&credential, now_ms(), true).await?;
                let agent = domain.create_agent(&principal, body, now_ms()).await?;
                return Ok(
                    json!({"commandState":if agent.state=="active" {"active"} else {"pending"},"creation":{"agent":agent},"pendingReason":null}),
                );
            }
            if path == "/hagency/api/v1/agents/discover" && method == salvo::http::Method::GET {
                let mut after = None;
                for (key, value) in
                    url::form_urlencoded::parse(req.uri().query().unwrap_or("").as_bytes())
                {
                    if key != "after" || after.replace(value.into_owned()).is_some() {
                        return Err(Error::Invalid("invalid_discovery_query"));
                    }
                }
                let (agents, next_after) = domain
                    .discover_agents_page(&principal, after.as_deref(), now_ms())
                    .await?;
                return Ok(json!({"agents":agents,"nextAfter":next_after}));
            }
            let parts = path.split('/').collect::<Vec<_>>();
            if parts.len() == 7
                && parts[4] == "agents"
                && parts[6] == "visibility"
                && method == salvo::http::Method::PUT
            {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Audience {
                    visibility: crate::domain::AgentVisibility,
                }
                let body: Audience = req
                    .parse_json()
                    .await
                    .map_err(|_| Error::Invalid("invalid_arguments"))?;
                return Ok(
                    json!({"agent":domain.set_visibility(&principal,parts[5],body.visibility,now_ms()).await?}),
                );
            }
            if parts.len() == 7
                && parts[4] == "agents"
                && parts[6] == "owner-direct"
                && method == salvo::http::Method::GET
            {
                let agent = domain.agent(&principal, parts[5], now_ms()).await?;
                let binding = domain
                    .bindings(&principal, &agent.id, now_ms())
                    .await?
                    .into_iter()
                    .find(|b| b.scope_kind == "owner_direct");
                return Ok(
                    json!({"ownerDirectRoomId":agent.owner_direct_room_id,"binding":binding}),
                );
            }
            if parts.len() == 7
                && parts[4] == "agents"
                && parts[6] == "owner-direct"
                && method == salvo::http::Method::POST
            {
                if !self.startup_ready() {
                    return Err(Error::Unavailable("appservice_startup_not_ready"));
                }
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct OwnerDirect {
                    room_id: String,
                }
                let body: OwnerDirect = req
                    .parse_json()
                    .await
                    .map_err(|_| Error::Invalid("invalid_arguments"))?;
                let agent = domain.agent(&principal, parts[5], now_ms()).await?;
                let facts = gateway
                    .room(&body.room_id, "", &principal.mxid, Some(&agent.puppet_mxid))
                    .await?;
                let creation = domain
                    .adopt_owner_direct(&principal, &agent.id, &body.room_id, &facts, now_ms())
                    .await?;
                return Ok(
                    json!({"ownerDirectRoomId":body.room_id,"commandState":if creation.binding.state=="active" {"active"}else{"pending"},"creation":creation}),
                );
            }
            if parts.len() == 7
                && parts[4] == "agents"
                && parts[6] == "execution-device"
                && method == salvo::http::Method::PUT
            {
                let principal = self.store.authenticate(&credential, now_ms(), true).await?;
                let body: crate::domain::SetExecutionDevice = req
                    .parse_json()
                    .await
                    .map_err(|_| Error::Invalid("invalid_arguments"))?;
                return Ok(
                    json!({"agent":domain.set_execution_device(&principal,parts[5],body,now_ms()).await?}),
                );
            }

            if parts.len() == 7
                && parts[4] == "projects"
                && parts[6] == "rooms"
                && method == salvo::http::Method::GET
            {
                let project = domain.project(&principal, parts[5], now_ms()).await?;
                if !gateway.visible(&project.space_id, &principal.mxid).await? {
                    return Err(Error::Unauthorized("project_membership_required"));
                }
                let registered = domain
                    .registered_rooms(&principal, &project.id, now_ms())
                    .await?;
                let mut pending = registered.into_iter();
                let mut checks = tokio::task::JoinSet::new();
                let mut rooms = Vec::new();
                let mut children = Vec::new();
                loop {
                    while checks.len() < 8 {
                        let Some(room) = pending.next() else {
                            break;
                        };
                        let gateway = gateway.clone();
                        let actor = principal.mxid.clone();
                        let space = project.space_id.clone();
                        checks.spawn(async move {
                            let (candidate, metadata) = tokio::time::timeout(
                                std::time::Duration::from_secs(8),
                                gateway.room_navigation_facts(&room.room_id, &space, &actor),
                            )
                            .await
                            .map_err(|_| Error::Unavailable("matrix_state_timeout"))??;
                            Ok::<_, Error>((room, metadata, candidate))
                        });
                    }
                    let Some(checked) = checks.join_next().await else {
                        break;
                    };
                    let (room, metadata, candidate) =
                        checked.map_err(|_| Error::Unavailable("matrix_state_unavailable"))??;
                    if candidate {
                        children.push(room.room_id.clone());
                    }
                    if let Some(metadata) = metadata {
                        let mut value = serde_json::to_value(room)
                            .map_err(|_| Error::Unavailable("invalid_room_response"))?;
                        value["name"] = metadata["name"].clone();
                        value["topic"] = metadata["topic"].clone();
                        value["membership"] = metadata["membership"].clone();
                        rooms.push(value);
                    }
                }
                self.store
                    .authenticate(&credential, now_ms(), false)
                    .await?;
                let navigation = domain
                    .board
                    .reconcile_room_default(&project.id, children)
                    .await?;
                for room in &mut rooms {
                    room["isDefault"] = json!(room["roomId"] == navigation["roomId"]);
                }
                rooms.sort_by_key(|r| {
                    (
                        r["isDefault"] != true,
                        r["name"].as_str().unwrap_or("").to_lowercase(),
                        r["roomId"].as_str().unwrap_or("").to_owned(),
                    )
                });
                return Ok(
                    json!({"rooms":rooms,"navigationRevision":navigation["revision"],"hasRegisteredRooms":navigation["roomId"].is_string()}),
                );
            }
            if parts.len() == 7 && parts[4] == "commands" && method == salvo::http::Method::GET {
                let creation = domain
                    .command_status(&principal, parts[5], parts[6], now_ms())
                    .await?;
                let state = match creation
                    .binding
                    .as_ref()
                    .map(|b| b.state.as_str())
                    .unwrap_or(creation.agent.state.as_str())
                {
                    "active" => "active",
                    "joining" | "creating" => "pending",
                    other => other,
                };
                return Ok(
                    json!({"operation":parts[5],"idempotencyKey":parts[6],"commandState":state,"creation":creation}),
                );
            }
            if (parts.len() == 6 || parts.len() == 7) && parts[4] == "bindings" {
                let binding = domain.binding(&principal, parts[5], now_ms()).await?;
                if parts.len() == 6 && method == salvo::http::Method::GET {
                    return Ok(json!({"binding":binding}));
                }
                // Additional pool Agent rooms have no owner pause or reply policy:
                // the owner can only leave them, which the reconciler completes.
                if crate::domain::is_shared_room_binding(&binding.id) {
                    if parts.len() == 6 && method == salvo::http::Method::DELETE {
                        return Ok(
                            json!({"binding":domain.leave_shared_room(&principal,&binding.id,now_ms()).await?}),
                        );
                    }
                    if parts.len() == 7
                        && ((parts[6] == "reply-policy" && method == salvo::http::Method::PUT)
                            || (matches!(parts[6], "pause" | "resume")
                                && method == salvo::http::Method::POST))
                    {
                        return Err(Error::Conflict("shared_room_binding_operation_unsupported"));
                    }
                }
                if parts.len() == 7
                    && parts[6] == "reply-policy"
                    && method == salvo::http::Method::PUT
                {
                    #[derive(Deserialize)]
                    #[serde(rename_all = "camelCase", deny_unknown_fields)]
                    struct ReplyPolicy {
                        thread_auto_reply: bool,
                    }
                    let body: ReplyPolicy = req
                        .parse_json()
                        .await
                        .map_err(|_| Error::Invalid("invalid_arguments"))?;
                    return Ok(
                        json!({"binding":domain.set_thread_auto_reply(&principal,&binding.id,body.thread_auto_reply,now_ms()).await?}),
                    );
                }
                if parts.len() == 6 && method == salvo::http::Method::DELETE {
                    // Durable desired state comes first. A trusted lifecycle worker
                    // completes the actual Matrix departure independently of login.
                    return Ok(
                        json!({"binding":domain.leave_binding(&principal,&binding.id,now_ms()).await?}),
                    );
                }
                if parts.len() == 7 && method == salvo::http::Method::POST {
                    if parts[6] == "pause" {
                        return Ok(
                            json!({"binding":domain.suspend_binding(&principal,&binding.id,now_ms()).await?}),
                        );
                    }
                    if parts[6] == "resume" {
                        let agent = domain
                            .agent(&principal, &binding.agent_id, now_ms())
                            .await?;
                        let space = match &binding.project_id {
                            Some(project) => {
                                domain
                                    .project(&principal, project, now_ms())
                                    .await?
                                    .space_id
                            }
                            None => String::new(),
                        };
                        let facts = gateway
                            .room(
                                &binding.room_id,
                                &space,
                                &principal.mxid,
                                Some(&agent.puppet_mxid),
                            )
                            .await?;
                        return Ok(
                            json!({"binding":domain.resume_binding(&principal,&binding.id,&facts,now_ms()).await?}),
                        );
                    }
                }
            }
            if parts.len() == 7
                && parts[4] == "projects"
                && parts[6] == "creation-policy"
                && method == salvo::http::Method::PUT
            {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Policy {
                    expected_revision: i64,
                    policy: crate::domain::CreationPolicy,
                }
                let body: Policy = req
                    .parse_json()
                    .await
                    .map_err(|_| Error::Invalid("invalid_arguments"))?;
                let project = domain.project(&principal, parts[5], now_ms()).await?;
                let facts = gateway
                    .admin(&project.space_id, &principal.mxid, None)
                    .await?;
                return Ok(
                    json!({"project":domain.set_project_policy(&principal,&project.id,body.expected_revision,body.policy,&facts,now_ms()).await?}),
                );
            }
            if parts.len() == 7
                && parts[4] == "projects"
                && parts[6] == "service-state"
                && method == salvo::http::Method::GET
            {
                let project = domain.project(&principal, parts[5], now_ms()).await?;
                let facts = gateway
                    .admin(&project.space_id, &principal.mxid, None)
                    .await?;
                if !facts.joined {
                    return Err(Error::Unauthorized("project_membership_required"));
                }
                let mut state = domain
                    .service_state(&principal, &project.id, None, now_ms())
                    .await?;
                state["canManagePolicy"] = json!(facts.is_space && facts.can_manage_policy);
                return Ok(state);
            }
            if parts.len() == 7
                && parts[4] == "projects"
                && matches!(parts[6], "pause-service" | "clear-service-pause")
                && method == salvo::http::Method::POST
            {
                if !req
                    .payload()
                    .await
                    .map_err(|_| Error::Invalid("invalid_arguments"))?
                    .is_empty()
                {
                    return Err(Error::Invalid("invalid_arguments"));
                }
                let project = domain.project(&principal, parts[5], now_ms()).await?;
                let facts = gateway
                    .admin(&project.space_id, &principal.mxid, None)
                    .await?;
                let paused = parts[6] == "pause-service";
                let affected = if paused {
                    domain
                        .suspend_project_bindings(&principal, &project.id, &facts, now_ms())
                        .await?
                } else {
                    domain
                        .clear_project_pause(&principal, &project.id, &facts, now_ms())
                        .await?
                };
                return Ok(
                    json!({"servicePaused":paused,"affectedBindings":affected,"ownerResumeRequired":!paused}),
                );
            }
            if parts.len() == 9 && parts[4] == "projects" && parts[6] == "rooms" {
                let room = percent_encoding::percent_decode_str(parts[7])
                    .decode_utf8()
                    .map_err(|_| Error::Invalid("invalid_room_id"))?
                    .into_owned();
                if room.contains('/') || room.contains('?') || room.contains('#') {
                    return Err(Error::Invalid("invalid_room_id"));
                }
                let project = domain.project(&principal, parts[5], now_ms()).await?;
                if parts[8] == "agents" && method == salvo::http::Method::GET {
                    // A Room member need not be a Space member. Conversely Space
                    // membership alone never reveals a private Room's roster.
                    let facts = gateway
                        .admin(&room, &principal.mxid, Some(&project.space_id))
                        .await?;
                    if !facts.joined
                        || facts.linked_space_id.as_deref() != Some(project.space_id.as_str())
                    {
                        return Err(Error::Unauthorized("room_membership_required"));
                    }
                    let mut agents = Vec::new();
                    for agent in domain
                        .room_roster(&principal, &project.id, &room, now_ms())
                        .await?
                    {
                        if gateway.visible(&room, &agent.puppet_mxid).await? {
                            agents.push(agent);
                        }
                    }
                    self.store
                        .authenticate(&credential, now_ms(), false)
                        .await?;
                    return Ok(json!({"agents":agents}));
                }
                if parts[8] == "service-state" && method == salvo::http::Method::GET {
                    if !gateway.visible(&project.space_id, &principal.mxid).await?
                        || !gateway.visible(&room, &principal.mxid).await?
                    {
                        return Err(Error::Unauthorized("room_membership_required"));
                    }
                    let facts = gateway
                        .admin(&room, &principal.mxid, Some(&project.space_id))
                        .await?;
                    let mut state = domain
                        .service_state(&principal, &project.id, Some(&room), now_ms())
                        .await?;
                    state["canManagePolicy"] = json!(
                        facts.joined
                            && facts.linked_space_id.as_deref() == Some(project.space_id.as_str())
                            && facts.can_manage_policy
                    );
                    return Ok(state);
                }
                let facts = gateway
                    .admin(room.as_str(), &principal.mxid, Some(&project.space_id))
                    .await?;
                if parts[8] == "creation-policy" && method == salvo::http::Method::PUT {
                    #[derive(Deserialize)]
                    #[serde(rename_all = "camelCase", deny_unknown_fields)]
                    struct Policy {
                        expected_revision: i64,
                        policy: crate::domain::RoomCreationPolicy,
                    }
                    let body: Policy = req
                        .parse_json()
                        .await
                        .map_err(|_| Error::Invalid("invalid_arguments"))?;
                    return Ok(
                        json!({"room":domain.set_room_policy(&principal,room.as_str(),&project.id,body.expected_revision,body.policy,&facts,now_ms()).await?}),
                    );
                }
                if matches!(parts[8], "pause-service" | "clear-service-pause")
                    && method == salvo::http::Method::POST
                {
                    if !req
                        .payload()
                        .await
                        .map_err(|_| Error::Invalid("invalid_arguments"))?
                        .is_empty()
                    {
                        return Err(Error::Invalid("invalid_arguments"));
                    }
                    let paused = parts[8] == "pause-service";
                    let affected = if paused {
                        domain
                            .suspend_room_bindings(
                                &principal,
                                &project.id,
                                room.as_str(),
                                &facts,
                                now_ms(),
                            )
                            .await?
                    } else {
                        domain
                            .clear_room_pause(
                                &principal,
                                &project.id,
                                room.as_str(),
                                &facts,
                                now_ms(),
                            )
                            .await?
                    };
                    return Ok(
                        json!({"servicePaused":paused,"affectedBindings":affected,"ownerResumeRequired":!paused}),
                    );
                }
            }
            if parts.len() == 6 && parts[4] == "agents" {
                if method == salvo::http::Method::GET {
                    return Ok(json!({"agent":domain.agent(&principal,parts[5],now_ms()).await?}));
                }
                if method == salvo::http::Method::DELETE {
                    return Ok(
                        json!({"agent":domain.retire_agent(&principal,parts[5],now_ms()).await?}),
                    );
                }
            }
            if parts.len() == 7 && parts[4] == "agents" {
                if parts[6] == "bindings" && method == salvo::http::Method::GET {
                    return Ok(
                        json!({"bindings":domain.bindings(&principal,parts[5],now_ms()).await?}),
                    );
                }
                if parts[6] == "bindings" && method == salvo::http::Method::POST {
                    if !self.startup_ready() {
                        return Err(Error::Unavailable("appservice_startup_not_ready"));
                    }
                    let body: crate::domain::BindRoom = req
                        .parse_json()
                        .await
                        .map_err(|_| Error::Invalid("invalid_arguments"))?;
                    domain.room_agent(&principal, parts[5], now_ms()).await?;
                    domain
                        .project(&principal, &body.project_id, now_ms())
                        .await?;
                    self.accept_service_invitation(gateway, &body.room_id)
                        .await?;
                    if let Some(matrix) = &self.matrix_client
                        && let Some(creation) = domain
                            .try_bind_shared_room(&principal, parts[5], &body, gateway, matrix)
                            .await?
                    {
                        return Ok(json!({"creation":creation}));
                    }
                    let agent = domain.agent(&principal, parts[5], now_ms()).await?;
                    let project = domain
                        .project(&principal, &body.project_id, now_ms())
                        .await?;
                    self.accept_service_invitation(gateway, &body.room_id)
                        .await?;
                    let facts = gateway
                        .room(
                            &body.room_id,
                            &project.space_id,
                            &principal.mxid,
                            Some(&agent.puppet_mxid),
                        )
                        .await?;
                    let creation = domain
                        .bind_room(&principal, &agent.id, body, &facts, now_ms())
                        .await?;
                    return self
                        .provision_creation(
                            domain,
                            gateway,
                            &principal,
                            creation,
                            &project.space_id,
                        )
                        .await;
                }
                if method == salvo::http::Method::POST && parts[6] == "pause" {
                    return Ok(
                        json!({"agent":domain.suspend_agent(&principal,parts[5],now_ms()).await?}),
                    );
                }
                if method == salvo::http::Method::POST && parts[6] == "resume" {
                    return Ok(
                        json!({"agent":domain.resume_agent(&principal,parts[5],now_ms()).await?}),
                    );
                }
            }
            if parts.len() == 8
                && parts[4] == "projects"
                && parts[6] == "rooms"
                && parts[7] == "adopt"
                && method == salvo::http::Method::POST
            {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", deny_unknown_fields)]
                struct Adopt {
                    room_id: String,
                }
                let body: Adopt = req
                    .parse_json()
                    .await
                    .map_err(|_| Error::Invalid("invalid_arguments"))?;
                let project = domain.project(&principal, parts[5], now).await?;
                let space = gateway
                    .admin(&project.space_id, &principal.mxid, None)
                    .await?;
                let room = gateway
                    .admin(&body.room_id, &principal.mxid, Some(&project.space_id))
                    .await?;
                return Ok(
                    json!({"room":domain.register_room(&principal,&project.id,&body.room_id,&space,&room,now_ms()).await?}),
                );
            }
        }
        Err(Error::Invalid("unsupported_operation"))
    }
}
/// The authorization window a client asks for when it presents its proof.
///
/// Only the second header asks for more than the default window. A client
/// sends it to declare that it shares one local session per server session,
/// so that a longer window costs it nothing. The first header,
/// `x-hagency-authorization-window-ms`, is what the first clients sent while
/// they still made one local session per call, and under a longer window
/// they refuse their own calls: it is accepted and not read, so it keeps the
/// default window. When both are sent, the second decides. A client that
/// sends nothing readable in it keeps the default window.
fn requested_window(req: &Request) -> Option<i64> {
    req.headers()
        .get("x-hagency-authorization-window-v2-ms")?
        .to_str()
        .ok()?
        .parse()
        .ok()
}
/// A client that sends `x-hagency-activity-window: session` takes an activity
/// lease issued to its device as long as the authorization window it was
/// granted, and follows that window: the answer is the window. That window is
/// longer than the default only for a client that asked for one with the
/// second header (`requested_window`), so a client that sends this header
/// alone follows thirty seconds. Any other client checks each lease against
/// thirty seconds and follows none.
fn activity_window(req: &Request, granted: i64) -> Option<i64> {
    req.headers()
        .get("x-hagency-activity-window")
        .is_some_and(|value| value.as_bytes() == b"session")
        .then_some(granted)
}
/// The one `roomId` parameter of a Room lookup; any other query is malformed.
fn room_query(req: &Request) -> Result<String> {
    let mut room = None;
    for (key, value) in url::form_urlencoded::parse(req.uri().query().unwrap_or("").as_bytes()) {
        if key != "roomId" || room.replace(value.into_owned()).is_some() {
            return Err(Error::Invalid("invalid_room_id"));
        }
    }
    room.ok_or(Error::Invalid("invalid_room_id"))
}
/// Projects whose Space the actor has joined, decorated with Space metadata.
/// Candidates still require a current membership check. One unreadable Space must
/// not take the endpoint down for everyone. A failed read is treated like a
/// non-member snapshot: the project is omitted (never shown), keeping the
/// listing fail-closed. If every candidate read fails, report the outage.
async fn joined_project_views(
    gateway: &crate::gateway::Gateway,
    mut projects: Vec<crate::domain::Project>,
    actor: &str,
) -> Result<Vec<Value>> {
    if projects.is_empty() {
        return Ok(vec![]);
    }
    if let Some(joined) = gateway.project_candidates(actor, &projects).await {
        projects.retain(|project| joined.contains(&project.space_id));
    }
    let mut failed_reads = 0;
    let candidate_count = projects.len();
    let mut views = Vec::new();
    for project in projects {
        let metadata = match gateway.member_metadata(&project.space_id, actor).await {
            Ok(Some(metadata)) => metadata,
            Ok(None) => continue,
            Err(error) => {
                failed_reads += 1;
                tracing::warn!(
                    project_id = %project.id,
                    space_id = %project.space_id,
                    %error,
                    "skipping project whose Matrix Space state could not be read"
                );
                continue;
            }
        };
        let mut value = serde_json::to_value(project)
            .map_err(|_| Error::Unavailable("invalid_project_response"))?;
        value["name"] = metadata["name"].clone();
        value["topic"] = metadata["topic"].clone();
        views.push(value);
    }
    if candidate_count > 0 && failed_reads == candidate_count {
        return Err(Error::Unavailable("matrix_state_unavailable"));
    }
    Ok(views)
}
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}
#[handler]
impl App {
    async fn handle(&self, req: &mut Request, res: &mut Response) {
        res.add_header("cache-control", "no-store", true).unwrap();
        // Bodies embed user-supplied content (e.g. base64 board attachments);
        // they must only ever be interpreted as the declared JSON.
        res.add_header("x-content-type-options", "nosniff", true)
            .unwrap();
        match self.call(req).await {
            Ok(value) => {
                if value["commandState"] == "pending" {
                    res.status_code(StatusCode::ACCEPTED);
                }
                res.render(Json(value));
            }
            Err(error) => {
                if let Error::Database(source) = &error {
                    tracing::warn!(
                        code = "storage_unavailable",
                        category = crate::storage_diagnostics::category(source),
                        "Agent API database request failed"
                    );
                }
                res.status_code(StatusCode::from_u16(error.status()).unwrap());
                res.render(Json(json!({"code":error.to_string()})));
            }
        }
    }
}

#[derive(Clone)]
struct WorkerHealth {
    startup: Arc<AtomicBool>,
    workers: crate::worker_runtime::WorkerRuntime,
    pasion_queue_healthy: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}
#[handler]
impl WorkerHealth {
    async fn handle(&self, res: &mut Response) {
        let health = self.workers.health();
        let startup = self.startup.load(Ordering::Acquire);
        let pasion_queue = self.pasion_queue_healthy.as_ref().map(|check| check());
        res.status_code(
            if startup && health.healthy && pasion_queue.unwrap_or(true) {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            },
        );
        res.add_header("cache-control", "no-store", true).ok();
        let mut body = json!({"startupRoundtripConfirmed":startup,"workers":health});
        if let Some(healthy) = pasion_queue {
            body["pasionQueue"] = json!(if healthy { "ok" } else { "unavailable" });
        }
        res.render(Json(body));
    }
}

#[cfg(test)]
mod worker_health_tests {
    use salvo::Service;
    use salvo::test::{ResponseExt, TestClient};

    use super::*;
    #[tokio::test]
    async fn runtime_health_http_preserves_startup_latch_and_rejects_failed_or_stopping_workers() {
        let startup = Arc::new(AtomicBool::new(false));
        let workers = crate::worker_runtime::WorkerRuntime::default();
        let ctx = workers.queue("fixture");
        let queue_health = Arc::new(AtomicBool::new(true));
        let service = Service::new(Router::with_path("workers-healthz").get(WorkerHealth {
            startup: startup.clone(),
            workers: workers.clone(),
            pasion_queue_healthy: Some(Arc::new({
                let queue_health = queue_health.clone();
                move || queue_health.load(Ordering::Acquire)
            })),
        }));
        let mut response = TestClient::get("http://localhost/workers-healthz")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::SERVICE_UNAVAILABLE));
        assert_eq!(
            response.take_json::<Value>().await.unwrap()["startupRoundtripConfirmed"],
            false
        );
        startup.store(true, Ordering::Release);
        assert_eq!(
            TestClient::get("http://localhost/workers-healthz")
                .send(&service)
                .await
                .status_code,
            Some(StatusCode::OK)
        );
        queue_health.store(false, Ordering::Release);
        let mut response = TestClient::get("http://localhost/workers-healthz")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::SERVICE_UNAVAILABLE));
        assert_eq!(
            response.take_json::<Value>().await.unwrap()["pasionQueue"],
            "unavailable"
        );
        queue_health.store(true, Ordering::Release);
        for _ in 0..3 {
            ctx.finish(&Err(Error::Unavailable("fixture_outage")));
        }
        let mut response = TestClient::get("http://localhost/workers-healthz")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::SERVICE_UNAVAILABLE));
        let body = response.take_json::<Value>().await.unwrap();
        assert_eq!(body["startupRoundtripConfirmed"], true);
        assert_eq!(body["workers"]["queues"][0]["consecutiveFailures"], 3);
        ctx.finish(&Ok(()));
        assert_eq!(
            TestClient::get("http://localhost/workers-healthz")
                .send(&service)
                .await
                .status_code,
            Some(StatusCode::OK)
        );
        workers.begin_shutdown();
        assert_eq!(
            TestClient::get("http://localhost/workers-healthz")
                .send(&service)
                .await
                .status_code,
            Some(StatusCode::SERVICE_UNAVAILABLE)
        );
        assert!(startup.load(Ordering::Acquire));
    }
}

#[cfg(test)]
mod project_list_tests {
    use super::*;
    use crate::domain::Project;
    use crate::gateway::Gateway;

    const ACTOR: &str = "@alice:example.test";

    fn project(id: &str, space: &str) -> Project {
        Project {
            archived: false,
            id: id.into(),
            space_id: space.into(),
            active: true,
            creation_policy: "{}".into(),
            revision: 1,
        }
    }
    fn space(name: &str, members: &[&str]) -> Vec<Value> {
        let mut state = vec![
            json!({"type":"m.room.create","state_key":"","content":{"type":"m.space"}}),
            json!({"type":"m.room.name","state_key":"","content":{"name":name}}),
        ];
        state.extend(members.iter().map(
            |m| json!({"type":"m.room.member","state_key":m,"content":{"membership":"join"}}),
        ));
        state
    }
    fn gateway() -> Gateway {
        Gateway::new(
            Arc::new(|room: String| {
                Box::pin(async move {
                    match room.as_str() {
                        "!joined:example.test" => Ok(space("Joined", &[ACTOR])),
                        "!other:example.test" => Ok(space("Other", &["@bob:example.test"])),
                        "!also:example.test" => Ok(space("Also", &[ACTOR, "@bob:example.test"])),
                        "!excluded:example.test" => panic!("index miss reached full state lookup"),
                        "!invalid:example.test" => Err(Error::Invalid("invalid_room_id")),
                        _ => Err(Error::Unavailable("matrix_state_unavailable")),
                    }
                })
            }),
            "@_hagency_service:example.test".into(),
        )
    }

    #[tokio::test]
    async fn project_list_distinguishes_no_memberships_from_an_unavailable_index() {
        let projects = || vec![project("p1", "!joined:example.test")];
        let empty = gateway().with_joined_rooms(Arc::new(|actor, spaces| {
            Box::pin(async move {
                assert_eq!(actor, ACTOR);
                assert_eq!(spaces, ["!joined:example.test"]);
                Ok(Default::default())
            })
        }));
        assert!(
            joined_project_views(&empty, projects(), ACTOR)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            joined_project_views(&empty, vec![], ACTOR)
                .await
                .unwrap()
                .is_empty()
        );
        let failed = gateway().with_joined_rooms(Arc::new(|_, _| {
            Box::pin(async { Err(Error::Unavailable("matrix_state_unavailable")) })
        }));
        assert_eq!(
            joined_project_views(&failed, projects(), ACTOR)
                .await
                .unwrap()[0]["id"],
            "p1"
        );
    }

    #[tokio::test]
    async fn project_list_rechecks_index_hits_and_preserves_project_order() {
        let gateway = gateway().with_joined_rooms(Arc::new(|_, spaces| {
            Box::pin(async move {
                assert_eq!(spaces.len(), 4);
                Ok(spaces
                    .into_iter()
                    .filter(|room| room != "!excluded:example.test")
                    .collect())
            })
        }));
        let views = joined_project_views(
            &gateway,
            vec![
                project("p1", "!joined:example.test"),
                project("p2", "!other:example.test"),
                project("p3", "!also:example.test"),
                project("p4", "!excluded:example.test"),
            ],
            ACTOR,
        )
        .await
        .unwrap();
        let ids: Vec<_> = views
            .iter()
            .map(|view| view["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["p1", "p3"]);
    }

    #[tokio::test]
    async fn project_list_skips_unreadable_spaces_without_failing_or_leaking() {
        let views = joined_project_views(
            &gateway(),
            vec![
                project("p1", "!broken:example.test"),
                project("p2", "!joined:example.test"),
                project("p3", "!invalid:example.test"),
                project("p4", "!other:example.test"),
                project("p5", "!also:example.test"),
            ],
            ACTOR,
        )
        .await
        .unwrap();
        let ids: Vec<_> = views.iter().map(|v| v["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["p2", "p5"]);
        assert_eq!(views[0]["name"], "Joined");
        assert!(views[0]["topic"].is_null());
        assert_eq!(views[1]["name"], "Also");
    }

    #[tokio::test]
    async fn project_list_with_only_unreadable_spaces_reports_unavailable() {
        let error = joined_project_views(
            &gateway(),
            vec![
                project("p1", "!broken:example.test"),
                project("p2", "!invalid:example.test"),
            ],
            ACTOR,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            Error::Unavailable("matrix_state_unavailable")
        ));
    }

    #[tokio::test]
    async fn project_list_can_be_empty_when_no_visible_project_is_found() {
        for candidates in [
            vec![],
            vec![
                project("p1", "!other:example.test"),
                project("p2", "!broken:example.test"),
            ],
        ] {
            assert!(
                joined_project_views(&gateway(), candidates, ACTOR)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
    }
}
