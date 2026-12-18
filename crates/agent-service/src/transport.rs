//! Durable owner delivery and replies. Host-only facts are never accepted from HTTP
//! DTOs. ACK confirms local inbox persistence; execution start and completion are
//! separate durable transitions. Unknown executions are never automatically rerun.
use std::collections::BTreeSet;
use std::sync::Arc;

use diesel::sql_types::{BigInt, Bool, Integer, Nullable, Text};
use diesel::{
    BoolExpressionMethods, ExpressionMethods, IntoSql, OptionalExtension, QueryDsl, sql_query,
};
#[cfg(test)]
use diesel_async::SimpleAsyncConnection;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use serde::{Deserialize, Serialize};

use crate::store::Principal;
use crate::{Error, Result, entity_id, hash, key, secret_token};

#[path = "transport_e2ee.rs"]
mod e2ee;
#[path = "transport_history.rs"]
mod history;
#[path = "pause_notices.rs"]
pub(crate) mod pause_notices;
#[path = "processing.rs"]
mod processing;
// TODO(R4): transport.rs is over budget; live status messages live in their own module.
#[path = "progress_status.rs"]
pub(crate) mod progress_status;
#[path = "request_notices.rs"]
pub(crate) mod request_notices;
pub use history::{ExecutionHistoryPage, ExecutionHistorySnapshot, HistoryExecution};
pub use processing::ProcessingReceipt;

#[derive(Clone, Debug)]
pub struct Limits {
    pub max_lease_ms: i64,
    pub max_owner_events: i64,
    pub event_ttl_ms: i64,
    pub max_message_bytes: usize,
    pub max_batch: usize,
    pub worker_lease_ms: i64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_lease_ms: 120_000,
            max_owner_events: 10_000,
            event_ttl_ms: 86_400_000,
            max_message_bytes: 64 * 1024,
            max_batch: 100,
            worker_lease_ms: 30_000,
        }
    }
}
impl Limits {
    fn validate(&self) -> Result<()> {
        if !(1000..=120_000).contains(&self.max_lease_ms)
            || !(1..=1_000_000).contains(&self.max_owner_events)
            || !(1000..=2_592_000_000).contains(&self.event_ttl_ms)
            || !(1..=1024 * 1024).contains(&self.max_message_bytes)
            || !(1..=1000).contains(&self.max_batch)
            || !(1000..=120_000).contains(&self.worker_lease_ms)
        {
            return Err(Error::Invalid("invalid_transport_limits"));
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LeaseRef {
    pub agent_id: String,
    pub epoch: i64,
}
#[derive(Debug, Serialize, diesel::Queryable, diesel::QueryableByName)]
#[serde(rename_all = "camelCase")]
pub struct Lease {
    #[diesel(sql_type=Text)]
    pub agent_id: String,
    #[diesel(sql_type=Text)]
    pub owner_user_id: String,
    #[diesel(sql_type=Text)]
    pub device_id: String,
    #[diesel(sql_type=BigInt)]
    pub device_generation: i64,
    #[diesel(sql_type=BigInt)]
    pub epoch: i64,
    #[diesel(sql_type=BigInt)]
    pub expires_at_ms: i64,
}
/// Canonical event parsed from a verified Appservice transaction, never from a
/// client request. Mentions and relation fields retain canonical Matrix meaning.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoutedEvent {
    pub event_id: String,
    pub room_id: String,
    pub sender_mxid: String,
    pub body: String,
    pub mentioned_mxids: BTreeSet<String>,
    pub thread_root: Option<String>,
    pub encrypted: bool,
    pub is_edit: bool,
}
/// Trusted gateway observation of the exact owner, requester, puppet and Room.
#[derive(Clone, Debug)]
pub struct DeliveryFacts {
    pub owner_mxid: String,
    pub requester_mxid: String,
    pub puppet_mxid: String,
    pub room_id: String,
    pub space_id: String,
    pub observed_at_ms: i64,
    pub owner_in_space: bool,
    pub owner_in_room: bool,
    pub room_in_space: bool,
    pub requester_in_room: bool,
    pub puppet_in_room: bool,
    pub puppet_can_send_message: bool,
    pub encrypted: bool,
    pub owner_direct_valid: bool,
    /// Fresh room membership, independent of m.direct and binding scope.
    pub requires_mention: bool,
}
#[derive(Debug, Serialize, diesel::Queryable, diesel::QueryableByName)]
#[serde(rename_all = "camelCase")]
pub struct EventHeader {
    #[diesel(sql_type=Text)]
    pub id: String,
    #[diesel(sql_type=Text)]
    pub binding_id: String,
    #[diesel(sql_type=Text)]
    pub event_id: String,
    #[diesel(sql_type=Text)]
    pub room_id: String,
    #[diesel(sql_type=Text)]
    pub requester_mxid: String,
    #[diesel(sql_type=Text)]
    pub thread_root: String,
}
#[derive(Debug, Serialize, diesel::Queryable, diesel::QueryableByName)]
#[serde(rename_all = "camelCase")]
pub struct Dispatch {
    #[diesel(sql_type=Text)]
    pub id: String,
    #[diesel(sql_type=Text)]
    pub binding_id: String,
    #[diesel(sql_type=Text)]
    pub agent_id: String,
    #[diesel(sql_type=Text)]
    pub event_id: String,
    #[diesel(sql_type=Text)]
    pub room_id: String,
    #[diesel(sql_type=Text)]
    pub requester_mxid: String,
    #[diesel(sql_type=Text)]
    pub thread_root: String,
    #[diesel(sql_type=Text)]
    pub body: String,
    #[diesel(sql_type=Text)]
    pub state: String,
    #[diesel(sql_type=BigInt)]
    pub binding_generation: i64,
    #[diesel(sql_type=Nullable<BigInt>)]
    pub dispatch_epoch: Option<i64>,
    #[diesel(sql_type=Nullable<Text>)]
    pub dispatch_device_id: Option<String>,
    #[diesel(sql_type=Nullable<Text>)]
    pub execution_id: Option<String>,
    #[diesel(sql_type=Nullable<Text>)]
    pub outcome: Option<String>,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionStart {
    pub dispatch: Dispatch,
    pub newly_started: bool,
    /// Present only on a new start; set by the API after the context read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_context: Option<crate::room_context::RoomContext>,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubmitReply {
    pub dispatch_id: String,
    pub execution_id: String,
    pub body: String,
}
/// An executor's own encrypted reply, already sent with the Agent's device.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EncryptedReply {
    pub dispatch_id: String,
    pub execution_id: String,
    pub matrix_event_id: String,
}
#[derive(Debug, Serialize, diesel::Queryable, diesel::QueryableByName)]
#[serde(rename_all = "camelCase")]
pub struct ReplyIntent {
    #[diesel(sql_type=Text)]
    pub id: String,
    #[diesel(sql_type=Text)]
    pub owner_event_id: String,
    #[diesel(sql_type=Text)]
    pub requester_mxid: String,
    #[diesel(sql_type=Text)]
    pub agent_id: String,
    #[diesel(sql_type=Text)]
    pub binding_id: String,
    #[diesel(sql_type=Text)]
    pub owner_user_id: String,
    #[diesel(sql_type=Text)]
    pub room_id: String,
    #[diesel(sql_type=Text)]
    pub puppet_mxid: String,
    #[diesel(sql_type=Text)]
    pub thread_root: String,
    #[diesel(sql_type=Text)]
    pub body: String,
    #[diesel(sql_type=Text)]
    pub payload_digest: String,
    #[diesel(sql_type=Text)]
    pub matrix_txn_id: String,
    #[diesel(sql_type=BigInt)]
    pub binding_generation: i64,
    #[diesel(sql_type=BigInt)]
    pub dispatch_epoch: i64,
    /// Current explicit send authorization; original execution epoch stays immutable.
    #[diesel(sql_type=BigInt)]
    pub delivery_epoch: i64,
    #[diesel(sql_type=Text)]
    pub state: String,
    #[diesel(sql_type=Bool)]
    pub delivery_blocked: bool,
    #[diesel(sql_type=Nullable<Text>)]
    #[serde(skip_serializing)]
    pub worker_token: Option<String>,
    #[diesel(sql_type=BigInt)]
    pub worker_until_ms: i64,
    #[diesel(sql_type=Nullable<Text>)]
    pub matrix_event_id: Option<String>,
}
/// Trusted homeserver observation of a prior send, not a client claim. The
/// exact original Matrix transaction ID must be proven; matching text alone is
/// insufficient evidence that this dispatch was sent.
#[derive(Clone, Debug)]
pub struct ObservedReply {
    pub event_id: String,
    pub matrix_txn_id: String,
    pub sender_mxid: String,
    pub room_id: String,
    pub thread_root: String,
    pub body: String,
    pub observed_at_ms: i64,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RouteResult {
    Ignored,
    Queued { dispatch_id: String },
    Duplicate { dispatch_id: String },
}
#[derive(Clone, diesel::Queryable, diesel::QueryableByName)]
pub struct RoutingScope {
    #[diesel(sql_type=Text)]
    pub binding_id: String,
    #[diesel(sql_type=Text)]
    pub owner_user_id: String,
    #[diesel(sql_type=Text)]
    pub owner_mxid: String,
    #[diesel(sql_type=Text)]
    pub puppet_mxid: String,
    #[diesel(sql_type=Text)]
    pub agent_id: String,
    #[diesel(sql_type=Text)]
    pub room_id: String,
    #[diesel(sql_type=Text)]
    pub space_id: String,
    #[diesel(sql_type=BigInt)]
    pub binding_generation: i64,
    #[diesel(sql_type=Bool)]
    pub active: bool,
    #[diesel(sql_type=Bool)]
    pub service_paused: bool,
    #[diesel(sql_type=Bool)]
    pub thread_auto_reply: bool,
}

/// A short-lived proof for delivery only. It neither starts work nor extends a
/// run, and the client must reauthorize each message before sending it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentMessageAuthorization {
    pub agent_id: String,
    pub binding_id: String,
    pub binding_generation: i64,
    pub room_id: String,
    pub puppet_mxid: String,
    pub encrypted: bool,
    pub lease_epoch: i64,
    pub device_generation: i64,
    pub valid_until_ms: i64,
}
#[derive(diesel::Queryable, diesel::QueryableByName)]
struct Flag {
    #[diesel(sql_type=Bool)]
    matched: bool,
}
#[derive(diesel::QueryableByName)]
struct Puppet {
    #[diesel(sql_type=Text)]
    puppet_mxid: String,
}
#[derive(diesel::Queryable, diesel::QueryableByName)]
struct Clock {
    #[diesel(sql_type=BigInt)]
    now_ms: i64,
}
#[derive(diesel::Queryable, diesel::QueryableByName)]
struct Auth {
    #[diesel(sql_type=BigInt)]
    valid_until_ms: i64,
}
#[derive(diesel::Queryable, diesel::QueryableByName)]
struct Count {
    #[diesel(sql_type=BigInt)]
    total: i64,
}
#[derive(diesel::Queryable, diesel::QueryableByName)]
struct Existing {
    #[diesel(sql_type=Text)]
    id: String,
    #[diesel(sql_type=Text)]
    digest: String,
}
/// Personal Agent encrypted-event routing: the executor holds the Agent's
/// Matrix device and decrypts locally.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EncryptedDelivery {
    /// The executor holds the Agent's Matrix device and decrypts locally.
    #[default]
    ExecutorDevice,
}
const EXPIRABLE_EVENTS: &str = "state IN ('pending','offered','acknowledged','encrypted_pending','encrypted_offered','encrypted_acknowledged') AND created_at_ms<=$1 AND owner_user_id=$2";

#[derive(Clone)]
pub struct TransportStore {
    pub(crate) wakeups: crate::worker_runtime::WorkerWakeups,
    db: Arc<crate::database::Database>,
    limits: Limits,
    /// Whether `/gitfab` Room messages are GitFab commands (the orchestrator runs here).
    gitfab_commands: bool,
}
/// A `/gitfab` message a Human posted, waiting for the orchestrator.
#[derive(Clone, Debug, PartialEq, Eq, diesel::QueryableByName)]
pub(crate) struct OrchestratorCommand {
    #[diesel(sql_type = Text)]
    pub event_id: String,
    #[diesel(sql_type = Text)]
    pub room_id: String,
    #[diesel(sql_type = Nullable<Text>)]
    pub thread_root: Option<String>,
    #[diesel(sql_type = Text)]
    pub sender_mxid: String,
    #[diesel(sql_type = Text)]
    pub body: String,
}
/// Where and for whom a GitFab run works. `bindings` maps a workflow role to that Agent's binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OrchestratorRunInit {
    pub project_id: String,
    pub task_id: String,
    pub room_id: String,
    pub thread_root: String,
    pub requester_mxid: String,
    /// `{"coordinator","implementer","reviewer"}` → binding ID.
    pub bindings: serde_json::Value,
    /// `{"goal","gitBackend","repoRef","baselineSha","specRef"}`, recorded in every task event.
    pub context: serde_json::Value,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OrchestratorRun {
    pub id: String,
    pub init: OrchestratorRunInit,
    pub state: crate::orchestrator_flow::State,
    pub revision: i64,
    pub dispatch_id: Option<String>,
    /// The last stage's reply, passed on in the next stage message.
    pub handoff: Option<String>,
    /// Journal entries decided with this revision and not yet confirmed written.
    pub pending_events: serde_json::Value,
    pub updated_at_ms: i64,
}
/// What one transition of a run saves.
pub(crate) struct OrchestratorRunUpdate<'a> {
    pub state: &'a crate::orchestrator_flow::State,
    pub dispatch_id: Option<&'a str>,
    pub handoff: Option<&'a str>,
    pub pending_events: &'a serde_json::Value,
}
#[derive(diesel::QueryableByName)]
struct OrchestratorRunRow {
    #[diesel(sql_type = Text)]
    id: String,
    #[diesel(sql_type = Text)]
    project_id: String,
    #[diesel(sql_type = Text)]
    task_id: String,
    #[diesel(sql_type = Text)]
    room_id: String,
    #[diesel(sql_type = Text)]
    thread_root: String,
    #[diesel(sql_type = Text)]
    requester_mxid: String,
    #[diesel(sql_type = Text)]
    bindings: String,
    #[diesel(sql_type = Text)]
    context: String,
    #[diesel(sql_type = Text)]
    state: String,
    #[diesel(sql_type = BigInt)]
    revision: i64,
    #[diesel(sql_type = Nullable<Text>)]
    dispatch_id: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    handoff: Option<String>,
    #[diesel(sql_type = Text)]
    pending_events: String,
    #[diesel(sql_type = BigInt)]
    updated_at_ms: i64,
}
impl OrchestratorRunRow {
    fn into_run(self) -> Result<OrchestratorRun> {
        let parse = |text: &str| {
            serde_json::from_str::<serde_json::Value>(text)
                .map_err(|_| Error::Conflict("orchestrator_run_corrupt"))
        };
        let state = crate::orchestrator_flow::State::from_json(&parse(&self.state)?)
            .ok_or(Error::Conflict("orchestrator_run_corrupt"))?;
        Ok(OrchestratorRun {
            id: self.id,
            init: OrchestratorRunInit {
                project_id: self.project_id,
                task_id: self.task_id,
                room_id: self.room_id,
                thread_root: self.thread_root,
                requester_mxid: self.requester_mxid,
                bindings: parse(&self.bindings)?,
                context: parse(&self.context)?,
            },
            state,
            revision: self.revision,
            dispatch_id: self.dispatch_id,
            handoff: self.handoff,
            pending_events: parse(&self.pending_events)?,
            updated_at_ms: self.updated_at_ms,
        })
    }
}
const ORCHESTRATOR_RUN_COLUMNS: &str = "id,project_id,task_id,room_id,thread_root,requester_mxid,bindings::text AS bindings,context::text AS context,state::text AS state,revision,dispatch_id,handoff,pending_events::text AS pending_events,updated_at_ms";
/// Workflow roles a run must bind, and the context every task event carries.
pub(crate) const ORCHESTRATOR_ROLES: &[&str] = &["coordinator", "implementer", "reviewer"];
fn valid_orchestrator_init(init: &OrchestratorRunInit) -> bool {
    let text = |v: &serde_json::Value, k: &str| {
        v[k].as_str()
            .is_some_and(|s| !s.trim().is_empty() && s.len() <= 4096)
    };
    let sha = init.context["baselineSha"].as_str().is_some_and(|s| {
        matches!(s.len(), 40 | 64)
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    });
    ORCHESTRATOR_ROLES.iter().all(|r| text(&init.bindings, r))
        && ["goal", "repoRef", "specRef"]
            .iter()
            .all(|k| text(&init.context, k))
        && matches!(
            init.context["gitBackend"].as_str(),
            Some("github" | "gitcode")
        )
        && sha
        && !init.project_id.trim().is_empty()
        && !init.task_id.trim().is_empty()
}
/// Which dispatch of an orchestrator run a stage message belongs to.
#[derive(Clone, Debug)]
pub(crate) struct OrchestratedStage {
    pub run_id: String,
    /// One of spec, plan, execute, test, review, release.
    pub stage: &'static str,
    pub round: i32,
    pub attempt: i32,
}
/// How an event reaches `ingest_routed_inner`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Admission {
    Routed,
    /// The executor decrypted an encrypted event and confirmed who it addresses.
    Confirmed,
    /// A registered GitFab orchestrator stage message.
    Orchestrated,
}
impl TransportStore {
    /// Initialize only new transport tables in the fixed new-domain database.
    pub async fn open(url: &str, limits: Limits) -> Result<Self> {
        Self::open_shared(&crate::AgentDatabase::connect(url)?, limits).await
    }
    pub async fn open_shared(database: &crate::AgentDatabase, limits: Limits) -> Result<Self> {
        let url = database.url.as_str();
        limits.validate()?;
        let db = AsyncPgConnection::establish(url)
            .await
            .map_err(|_| Error::Unavailable("database_unavailable"))?;
        crate::migrations::transport(db).await?;
        Ok(Self {
            wakeups: database.wakeups.clone(),
            db: Arc::new(database.store_pool()),
            limits,
            gitfab_commands: false,
        })
    }
    /// Routes `/gitfab` messages to the orchestrator instead of to Agents.
    pub fn with_gitfab_commands(mut self, enabled: bool) -> Self {
        self.gitfab_commands = enabled;
        self
    }
    pub(crate) fn gitfab_commands(&self) -> bool {
        self.gitfab_commands
    }
    async fn clock(db: &mut AsyncPgConnection, now: i64) -> Result<i64> {
        Ok(sql_query(
            "SELECT greatest($1,(extract(epoch from clock_timestamp())*1000)::bigint) AS now_ms",
        )
        .bind::<BigInt, _>(now)
        .get_result::<Clock>(db)
        .await?
        .now_ms)
    }
    async fn authenticate(
        db: &mut AsyncPgConnection,
        p: &Principal,
        now: i64,
    ) -> Result<(i64, i64)> {
        crate::database::require_domain_writer(db).await?;
        Self::authenticate_device(db, p, now).await
    }

    async fn authenticate_device(
        db: &mut AsyncPgConnection,
        p: &Principal,
        now: i64,
    ) -> Result<(i64, i64)> {
        let auth=sql_query("SELECT s.valid_until_ms FROM hagency_agent_v1.sessions s JOIN hagency_agent_v1.users u ON u.id=s.user_id WHERE s.id=$1 AND u.id=$2 AND u.mxid=$3 AND u.subject=$4 AND s.client_id=$5 AND u.active AND NOT s.revoked FOR SHARE OF s,u")
            .bind::<Text,_>(&p.session_id).bind::<Text,_>(&p.user_id).bind::<Text,_>(&p.mxid).bind::<Text,_>(&p.subject).bind::<Text,_>(&p.client_id).get_result::<Auth>(db).await.map_err(unauthorized)?;
        let (device, generation) = device(p)?;
        {
            use crate::schema::agent_tables::devices as q;
            let params = (device, &p.user_id, &p.session_id, generation);
            q::table
                .select((true.into_sql::<diesel::sql_types::Bool>(),))
                .filter(
                    (((((q::id).eq(&params.0)).and((q::user_id).eq(&params.1)))
                        .and((q::session_id).eq(&params.2)))
                    .and((q::generation).eq(&params.3)))
                    .and(diesel::dsl::not(q::revoked)),
                )
                .for_share()
                .get_result::<Flag>(db)
                .await
        }
        .map_err(unauthorized)?;
        let now = Self::clock(db, now).await?;
        if auth.valid_until_ms <= now {
            return Err(Error::Unauthorized("authorization_expired"));
        }
        Ok((now, auth.valid_until_ms))
    }
    async fn scope(db: &mut AsyncPgConnection, binding: &str) -> Result<RoutingScope> {
        sql_query("SELECT b.id AS binding_id,a.owner_user_id,u.mxid AS owner_mxid,a.puppet_mxid,a.id AS agent_id,b.room_id,coalesce(p.space_id,'') AS space_id,b.generation AS binding_generation,b.thread_auto_reply,(u.active AND a.state='active' AND b.state='active' AND NOT b.admin_project_paused AND NOT b.admin_room_paused AND ((b.scope_kind='project' AND a.visibility='public' AND p.active AND r.active) OR (b.scope_kind='owner_direct' AND a.owner_direct_room_id=b.room_id))) AS active,(u.active AND a.state='active' AND b.state='suspended' AND b.owner_service_paused AND NOT b.admin_project_paused AND NOT b.admin_room_paused AND ((b.scope_kind='project' AND a.visibility='public' AND p.active AND r.active) OR (b.scope_kind='owner_direct' AND a.owner_direct_room_id=b.room_id))) AS service_paused FROM hagency_agent_v1.bindings b JOIN hagency_agent_v1.agents a ON a.id=b.agent_id JOIN hagency_agent_v1.users u ON u.id=a.owner_user_id LEFT JOIN hagency_agent_v1.projects p ON p.id=b.project_id LEFT JOIN hagency_agent_v1.rooms r ON r.room_id=b.room_id AND r.project_id=b.project_id WHERE b.id=$1")
            .bind::<Text,_>(binding).get_result(db).await.map_err(unauthorized)
    }
    /// Trusted gateway lookup, never directly exposed as a user HTTP endpoint.
    pub async fn binding_scope(&self, binding_id: &str) -> Result<RoutingScope> {
        self.db
            .transaction(async |db: &mut AsyncPgConnection| {
                let scope = Self::scope(db, binding_id).await?;
                if !scope.active {
                    return Err(Error::Unauthorized("binding_not_running"));
                }
                Ok(scope)
            })
            .await
    }
    /// Trusted AS routing discovery. Actual Matrix memberships still require live facts.
    pub async fn routing_scopes(&self, room_id: &str) -> Result<Vec<RoutingScope>> {
        self.db.transaction(async |db:&mut AsyncPgConnection| {

            let rows=sql_query("SELECT b.id AS binding_id,a.owner_user_id,u.mxid AS owner_mxid,a.puppet_mxid,a.id AS agent_id,b.room_id,coalesce(p.space_id,'') AS space_id,b.generation AS binding_generation,b.thread_auto_reply,(u.active AND a.state='active' AND b.state='active' AND NOT b.admin_project_paused AND NOT b.admin_room_paused AND ((b.scope_kind='project' AND a.visibility='public' AND p.active AND r.active) OR (b.scope_kind='owner_direct' AND a.owner_direct_room_id=b.room_id))) AS active,(u.active AND a.state='active' AND b.state='suspended' AND b.owner_service_paused AND NOT b.admin_project_paused AND NOT b.admin_room_paused AND ((b.scope_kind='project' AND a.visibility='public' AND p.active AND r.active) OR (b.scope_kind='owner_direct' AND a.owner_direct_room_id=b.room_id))) AS service_paused FROM hagency_agent_v1.bindings b JOIN hagency_agent_v1.agents a ON a.id=b.agent_id JOIN hagency_agent_v1.users u ON u.id=a.owner_user_id LEFT JOIN hagency_agent_v1.projects p ON p.id=b.project_id LEFT JOIN hagency_agent_v1.rooms r ON r.room_id=b.room_id AND r.project_id=b.project_id WHERE b.room_id=$1")
                .bind::<Text,_>(room_id).load::<RoutingScope>(db).await?;
            Ok(rows.into_iter().filter(|scope|scope.active||scope.service_paused).collect())
        }).await
    }
    /// Device-authenticated lookup of canonical requester/Room metadata. It never
    /// exposes body before gateway membership checks, and cannot cross owner scope.
    pub async fn owned_event_header(
        &self,
        p: &Principal,
        id: &str,
        now: i64,
    ) -> Result<EventHeader> {
        key(id)?;
        self.db
            .read_transaction(async |db: &mut AsyncPgConnection| {
                Self::authenticate_device(db, p, now).await?;
                {
                    use crate::schema::agent_tables::owner_events as q;
                    let params = (id, &p.user_id);
                    q::table
                        .select((
                            q::id,
                            q::binding_id,
                            q::event_id,
                            q::room_id,
                            q::requester_mxid,
                            q::thread_root,
                        ))
                        .filter(((q::id).eq(&params.0)).and((q::owner_user_id).eq(&params.1)))
                        .get_result(db)
                        .await
                }
                .map_err(unauthorized)
            })
            .await
    }
    async fn agent_active(db: &mut AsyncPgConnection, p: &Principal, agent: &str) -> Result<()> {
        crate::domain::require_assigned(db, p, agent).await?;
        {
            use crate::schema::agent_tables::agents as q;
            let params = (agent, &p.user_id);
            q::table
                .select((true.into_sql::<diesel::sql_types::Bool>(),))
                .filter(
                    (((q::id).eq(&params.0)).and((q::owner_user_id).eq(&params.1)))
                        .and((q::state).eq("active")),
                )
                .get_result::<Flag>(db)
                .await
        }
        .map_err(unauthorized)?;
        Ok(())
    }
    async fn invalidate_epoch(&self, db: &mut AsyncPgConnection, agent: &str) -> Result<()> {
        // Re-executing an in-flight tool after failover is unsafe. Retain unknown
        // state for explicit operator reconciliation; ACK alone is not execution.
        let changed = sql_query("UPDATE hagency_agent_v1.owner_events SET state=CASE WHEN state='running' THEN 'unknown' ELSE 'pending' END WHERE agent_id=$1 AND state IN ('offered','acknowledged','running')").bind::<Text,_>(agent).execute(db).await?;
        sql_query("UPDATE hagency_agent_v1.owner_events SET state=CASE WHEN state='encrypted_running' THEN 'encrypted_unknown' ELSE 'encrypted_pending' END WHERE agent_id=$1 AND state IN ('encrypted_offered','encrypted_acknowledged','encrypted_running')").bind::<Text,_>(agent).execute(db).await?;
        {
            use crate::schema::agent_tables::reply_outbox as q;
            let params = (agent,);
            diesel::update(q::table)
                .filter(((q::agent_id).eq(&params.0)).and((q::state).eq("pending")))
                .set((q::state.eq("cancelled"),))
                .execute(db)
                .await
        }?;
        if changed > 0 {
            crate::database::wake_after_commit(&self.wakeups.request_notices);
        }
        Ok(())
    }
    /// `takeover` must be an explicit same-owner user action, never automatic
    /// failover that pretends old disconnected local tools can be forcibly stopped.
    pub async fn acquire_lease(
        &self,
        p: &Principal,
        agent: &str,
        ttl_ms: i64,
        takeover: bool,
        history_snapshot: &ExecutionHistorySnapshot,
        now: i64,
    ) -> Result<Lease> {
        key(agent)?;
        history_snapshot.validate()?;
        if !(1000..=self.limits.max_lease_ms).contains(&ttl_ms) {
            return Err(Error::Invalid("invalid_lease_ttl"));
        }
        self.db.write_transaction(async |db:&mut AsyncPgConnection| {
            let (now,_)=Self::authenticate(db,p,now).await?;Self::agent_active(db,p,agent).await?;
            if history::snapshot(db,p,agent).await?!=*history_snapshot {return Err(Error::Conflict("execution_history_changed"));}
            let (now,until)=Self::authenticate(db,p,now).await?;let (device,generation)=device(p)?;
            let previous={
                use crate::schema::agent_tables::execution_leases as q;
                let params = (agent,);
                q::table
                    .select((
                        q::agent_id,
                        q::owner_user_id,
                        q::device_id,
                        q::device_generation,
                        q::epoch,
                        q::expires_at_ms,
                    ))
                    .filter((q::agent_id).eq(&params.0))
                    .get_result::<Lease>(db)
                    .await
            }.optional()?;
            let epoch=match previous {
                None=>1,
                Some(old) if old.device_id==device && old.device_generation==generation && old.expires_at_ms>now=>old.epoch,
                Some(old)=>{if old.expires_at_ms>now && !takeover {return Err(Error::Conflict("agent_leased_to_another_device"));}self.invalidate_epoch(db,agent).await?;old.epoch.checked_add(1).ok_or(Error::Conflict("lease_epoch_exhausted"))?}
            };
            let expires=now.checked_add(ttl_ms).ok_or(Error::Invalid("invalid_lease_ttl"))?.min(until);
            Ok(sql_query("INSERT INTO hagency_agent_v1.execution_leases(agent_id,owner_user_id,device_id,device_generation,epoch,expires_at_ms) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(agent_id) DO UPDATE SET device_id=EXCLUDED.device_id,device_generation=EXCLUDED.device_generation,epoch=EXCLUDED.epoch,expires_at_ms=EXCLUDED.expires_at_ms RETURNING agent_id,owner_user_id,device_id,device_generation,epoch,expires_at_ms")
                .bind::<Text,_>(agent).bind::<Text,_>(&p.user_id).bind::<Text,_>(device).bind::<BigInt,_>(generation).bind::<BigInt,_>(epoch).bind::<BigInt,_>(expires).get_result(db).await?)
        }).await
    }
    async fn lease(
        db: &mut AsyncPgConnection,
        p: &Principal,
        reference: &LeaseRef,
        now: i64,
    ) -> Result<Lease> {
        key(&reference.agent_id)?;
        if reference.epoch <= 0 {
            return Err(Error::Invalid("invalid_lease_epoch"));
        }
        crate::domain::require_assigned(db, p, &reference.agent_id).await?;
        let (id, generation) = device(p)?;
        sql_query("SELECT agent_id,owner_user_id,device_id,device_generation,epoch,expires_at_ms FROM hagency_agent_v1.execution_leases WHERE agent_id=$1 AND owner_user_id=$2 AND device_id=$3 AND device_generation=$4 AND epoch=$5 AND expires_at_ms>greatest($6,(extract(epoch from clock_timestamp())*1000)::bigint)")
            .bind::<Text,_>(&reference.agent_id).bind::<Text,_>(&p.user_id).bind::<Text,_>(id).bind::<BigInt,_>(generation).bind::<BigInt,_>(reference.epoch).bind::<BigInt,_>(now).get_result(db).await.map_err(unauthorized)
    }
    /// Read-only proof that this device holds the live lease of its assigned,
    /// active personal Agent. Returns the puppet for device-scoped Matrix issuance.
    pub async fn leased_puppet(
        &self,
        p: &Principal,
        reference: &LeaseRef,
        now: i64,
    ) -> Result<String> {
        self.db.read_transaction(async |db:&mut AsyncPgConnection| {
            let (now,_)=Self::authenticate_device(db,p,now).await?;Self::agent_active(db,p,&reference.agent_id).await?;Self::lease(db,p,reference,now).await?;
            Ok(sql_query("SELECT puppet_mxid FROM hagency_agent_v1.agents WHERE id=$1 AND owner_user_id=$2 AND execution_kind='personal'").bind::<Text,_>(&reference.agent_id).bind::<Text,_>(&p.user_id).get_result::<Puppet>(db).await.map_err(unauthorized)?.puppet_mxid)
        }).await
    }

    async fn message_scope(
        db: &mut AsyncPgConnection,
        p: &Principal,
        reference: &LeaseRef,
        binding: &str,
        generation: i64,
        now: i64,
    ) -> Result<(RoutingScope, Lease, i64, i64)> {
        key(binding)?;
        if generation <= 0 {
            return Err(Error::Invalid("invalid_binding_generation"));
        }
        let (now, session_until) = Self::authenticate_device(db, p, now).await?;
        Self::agent_active(db, p, &reference.agent_id).await?;
        let lease = Self::lease(db, p, reference, now).await?;
        let scope = Self::scope(db, binding).await?;
        if !scope.active
            || scope.owner_user_id != p.user_id
            || scope.agent_id != reference.agent_id
            || scope.binding_generation != generation
        {
            return Err(Error::Unauthorized("agent_message_scope_revoked"));
        }
        // Pool assignments use a different authority contract. A personal
        // execution lease must never authorize a pooled Agent's delivery.
        let puppet = sql_query("SELECT puppet_mxid FROM hagency_agent_v1.agents WHERE id=$1 AND owner_user_id=$2 AND execution_kind='personal'")
            .bind::<Text, _>(&reference.agent_id)
            .bind::<Text, _>(&p.user_id)
            .get_result::<Puppet>(db)
            .await
            .map_err(unauthorized)?;
        if puppet.puppet_mxid != scope.puppet_mxid {
            return Err(Error::Unauthorized("agent_message_scope_revoked"));
        }
        Ok((scope, lease, now, session_until))
    }

    /// Authenticate the request before asking Matrix for room facts; this
    /// result is internal to the gateway and is never an authorization to send.
    pub async fn agent_message_scope(
        &self,
        p: &Principal,
        reference: &LeaseRef,
        binding: &str,
        generation: i64,
        now: i64,
    ) -> Result<RoutingScope> {
        self.db
            .read_transaction(async |db: &mut AsyncPgConnection| {
                Ok(
                    Self::message_scope(db, p, reference, binding, generation, now)
                        .await?
                        .0,
                )
            })
            .await
    }

    /// Check fresh gateway-observed Matrix facts and recheck the current lease
    /// and immutable binding after the external Matrix request completes.
    pub async fn authorize_agent_message(
        &self,
        p: &Principal,
        reference: &LeaseRef,
        binding: &str,
        generation: i64,
        facts: &DeliveryFacts,
        now: i64,
    ) -> Result<AgentMessageAuthorization> {
        let scope = self
            .agent_message_scope(p, reference, binding, generation, now)
            .await?;
        // Commit a trusted membership/power denial independently of the
        // authorization transaction. A later denial must not roll its fence
        // back and revive messages captured under the old binding.
        self.observe_delivery_authority(Some(p), binding, &scope.owner_mxid, None, facts, now)
            .await?;
        self.db
            .write_transaction(async |db: &mut AsyncPgConnection| {
                let (scope, lease, now, session_until) =
                    Self::message_scope(db, p, reference, binding, generation, now).await?;
                facts_in_room(&scope, &scope.owner_mxid, facts, now)?;
                let current = Self::clock(db, now).await?;
                Self::lease(db, p, reference, current).await?;
                let valid_until_ms = lease
                    .expires_at_ms
                    .min(session_until)
                    .min(facts.observed_at_ms.saturating_add(30_000));
                if valid_until_ms <= current {
                    return Err(Error::Unauthorized("agent_message_authorization_expired"));
                }
                Ok(AgentMessageAuthorization {
                    agent_id: scope.agent_id,
                    binding_id: scope.binding_id,
                    binding_generation: scope.binding_generation,
                    room_id: scope.room_id,
                    puppet_mxid: scope.puppet_mxid,
                    encrypted: facts.encrypted,
                    lease_epoch: lease.epoch,
                    device_generation: lease.device_generation,
                    valid_until_ms,
                })
            })
            .await
    }
    pub async fn renew_lease(
        &self,
        p: &Principal,
        reference: &LeaseRef,
        ttl_ms: i64,
        now: i64,
    ) -> Result<Lease> {
        if !(1000..=self.limits.max_lease_ms).contains(&ttl_ms) {
            return Err(Error::Invalid("invalid_lease_ttl"));
        }
        self.db
            .write_transaction(async |db: &mut AsyncPgConnection| {
                let (now, until) = Self::authenticate(db, p, now).await?;
                Self::agent_active(db, p, &reference.agent_id).await?;
                key(&reference.agent_id)?;
                if reference.epoch <= 0 {
                    return Err(Error::Invalid("invalid_lease_epoch"));
                }
                let (device, generation) = device(p)?;
                // agent_active already checked the execution-device assignment.
                // Check lease ownership, epoch and liveness in the update itself.
                sql_query(
                    "UPDATE hagency_agent_v1.execution_leases
                     SET expires_at_ms=least($1,$2)
                     WHERE agent_id=$3 AND owner_user_id=$4 AND device_id=$5
                       AND device_generation=$6 AND epoch=$7
                       AND expires_at_ms>greatest($8,(extract(epoch from clock_timestamp())*1000)::bigint)
                     RETURNING agent_id,owner_user_id,device_id,device_generation,epoch,expires_at_ms",
                )
                .bind::<BigInt, _>(now.saturating_add(ttl_ms))
                .bind::<BigInt, _>(until)
                .bind::<Text, _>(&reference.agent_id)
                .bind::<Text, _>(&p.user_id)
                .bind::<Text, _>(device)
                .bind::<BigInt, _>(generation)
                .bind::<BigInt, _>(reference.epoch)
                .bind::<BigInt, _>(now)
                .get_result(db)
                .await
                .map_err(unauthorized)
            })
            .await
    }
    pub async fn release_lease(&self, p: &Principal, reference: &LeaseRef, now: i64) -> Result<()> {
        self.db
            .write_transaction(async |db: &mut AsyncPgConnection| {
                let (now, _) = Self::authenticate(db, p, now).await?;
                Self::lease(db, p, reference, now).await?;
                self.invalidate_epoch(db, &reference.agent_id).await?;
                sql_query(
                "UPDATE hagency_agent_v1.execution_leases SET expires_at_ms=$1 WHERE agent_id=$2",
            )
            .bind::<BigInt, _>(now)
            .bind::<Text, _>(&reference.agent_id)
            .execute(db)
            .await?;
                Ok(())
            })
            .await
    }
    async fn observe_delivery_authority(
        &self,
        principal: Option<&Principal>,
        binding: &str,
        requester: &str,
        event_id: Option<&str>,
        facts: &DeliveryFacts,
        now: i64,
    ) -> Result<()> {
        self.db.write_transaction(async |db: &mut AsyncPgConnection| {

            let now = Self::clock(db, now).await?;
            let scope = Self::scope(db, binding).await?;
            if let Some(p) = principal {
                Self::authenticate(db, p, now).await?;
                if scope.owner_user_id != p.user_id { return Err(Error::Unauthorized("transport_scope_not_authorized")); }
            }
            observation(&scope, requester, facts, now)?;
            let room = crate::domain::RoomFacts {
                owner_direct_valid:facts.owner_direct_valid,
                owner_mxid: facts.owner_mxid.clone(), room_id: facts.room_id.clone(),
                space_id: facts.space_id.clone(), observed_at_ms: facts.observed_at_ms,
                room_in_space: facts.room_in_space, owner_in_space: facts.owner_in_space,
                owner_in_room: facts.owner_in_room, service_can_invite: false,
                puppet_mxid: Some(facts.puppet_mxid.clone()), puppet_in_room: facts.puppet_in_room,
                encrypted: facts.encrypted,
            };
            crate::domain::DomainStore::fence_membership_loss(db, binding, Some(scope.binding_generation), &room, false, now).await?;
            // Speaking-right loss is a binding-wide proven denial. Never erase
            // uncertain network evidence or let restored permissions replay it.
            let binding_denied = !facts.puppet_can_send_message;
            if binding_denied {
                sql_query("UPDATE hagency_agent_v1.owner_events SET state=CASE WHEN state IN ('running','unknown') THEN 'unknown' ELSE 'cancelled' END,outcome='puppet_send_permission_revoked' WHERE binding_id=$1 AND binding_generation=$2 AND ($3 OR id=$4) AND state IN ('pending','offered','acknowledged','running','unknown')")
                    .bind::<Text,_>(binding).bind::<BigInt,_>(scope.binding_generation).bind::<Bool,_>(binding_denied)
                    .bind::<Nullable<Text>,_>(event_id).execute(db).await?;
                sql_query("UPDATE hagency_agent_v1.reply_outbox SET delivery_blocked=true,state=CASE WHEN state='pending' THEN 'cancelled' ELSE state END WHERE binding_id=$1 AND binding_generation=$2 AND ($3 OR owner_event_id=$4) AND state!='sent'")
                    .bind::<Text,_>(binding).bind::<BigInt,_>(scope.binding_generation).bind::<Bool,_>(binding_denied)
                    .bind::<Nullable<Text>,_>(event_id).execute(db).await?;
            }
            Ok(())
        }).await
    }
    async fn observe_event_authority(
        &self,
        p: &Principal,
        id: &str,
        f: &DeliveryFacts,
        now: i64,
    ) -> Result<()> {
        let event = {
            self.db
                .with_connection(async |db| Self::dispatch(&mut *db, p, id).await)
                .await?
        };
        self.observe_delivery_authority(
            Some(p),
            &event.binding_id,
            &event.requester_mxid,
            Some(id),
            f,
            now,
        )
        .await
    }
    async fn event_unexpired(
        db: &mut AsyncPgConnection,
        id: &str,
        ttl: i64,
        now: i64,
    ) -> Result<()> {
        let current = Self::clock(db, now).await?;
        let age = sql_query(
            "SELECT created_at_ms>$2 AS matched FROM hagency_agent_v1.owner_events WHERE id=$1",
        )
        .bind::<Text, _>(id)
        .bind::<BigInt, _>(current.saturating_sub(ttl))
        .get_result::<Flag>(db)
        .await?;
        if !age.matched {
            return Err(Error::Conflict("event_expired"));
        }
        Ok(())
    }
    async fn expire_pending(
        &self,
        db: &mut AsyncPgConnection,
        owner: &str,
        ttl: i64,
        now: i64,
    ) -> Result<usize> {
        let changed = sql_query(format!("UPDATE hagency_agent_v1.owner_events SET state=CASE WHEN state LIKE 'encrypted_%' THEN 'encrypted_cancelled' ELSE 'cancelled' END,outcome='expired' WHERE {EXPIRABLE_EVENTS}"))
            .bind::<BigInt,_>(now.saturating_sub(ttl)).bind::<Text,_>(owner).execute(db).await?;
        if changed > 0 {
            crate::database::wake_after_commit(&self.wakeups.request_notices);
        }
        Ok(changed)
    }
    /// Trusted AS routing worker: durable queue insert succeeds independently of
    /// client presence. A duplicate event never creates a second dispatch.
    pub async fn ingest_routed(
        &self,
        binding: &str,
        event: RoutedEvent,
        f: &DeliveryFacts,
        now: i64,
    ) -> Result<RouteResult> {
        self.ingest_routed_received(binding, event, f, now, now)
            .await
    }
    /// Original durable Appservice receive time, never a homeserver event clock.
    pub async fn ingest_routed_received(
        &self,
        binding: &str,
        event: RoutedEvent,
        f: &DeliveryFacts,
        received_at_ms: i64,
        now: i64,
    ) -> Result<RouteResult> {
        self.ingest_routed_inner(binding, event, f, received_at_ms, now, Admission::Routed)
            .await
    }
    /// GitFab orchestrator stage: the stage message the service posted into the task thread, admitted for
    /// the next stage's Agent. `event.sender_mxid` is the Human who started the run, so every membership,
    /// pause and queue check applies to them. Only an event registered with
    /// [`Self::register_orchestrated_stage`] for this binding is admitted, and no mention is required
    /// because service messages never carry one. Plaintext Rooms only.
    pub(crate) async fn ingest_orchestrated(
        &self,
        binding: &str,
        event: RoutedEvent,
        f: &DeliveryFacts,
        now: i64,
    ) -> Result<RouteResult> {
        if event.encrypted || f.encrypted {
            return Err(Error::Conflict("orchestrated_requires_plaintext"));
        }
        self.ingest_routed_inner(binding, event, f, now, now, Admission::Orchestrated)
            .await
    }
    /// Creates the run for a task thread, or returns the one it already has.
    pub(crate) async fn create_orchestrator_run(
        &self,
        init: &OrchestratorRunInit,
        now: i64,
    ) -> Result<OrchestratorRun> {
        matrix_id(&init.room_id, '!')?;
        matrix_id(&init.thread_root, '$')?;
        matrix_id(&init.requester_mxid, '@')?;
        if !valid_orchestrator_init(init) {
            return Err(Error::Invalid("invalid_orchestrator_run"));
        }
        let id = format!("orun_{}", entity_id()?);
        let state = crate::orchestrator_flow::State::NotStarted
            .to_json()
            .to_string();
        self.db.write_transaction(async |db: &mut AsyncPgConnection| {
            sql_query("INSERT INTO hagency_agent_v1.orchestrator_runs(id,project_id,task_id,room_id,thread_root,requester_mxid,bindings,context,state,created_at_ms,updated_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7::jsonb,$8::jsonb,$9::jsonb,$10,$10) ON CONFLICT DO NOTHING")
                .bind::<Text,_>(&id).bind::<Text,_>(&init.project_id).bind::<Text,_>(&init.task_id).bind::<Text,_>(&init.room_id)
                .bind::<Text,_>(&init.thread_root).bind::<Text,_>(&init.requester_mxid).bind::<Text,_>(init.bindings.to_string())
                .bind::<Text,_>(init.context.to_string()).bind::<Text,_>(&state).bind::<BigInt,_>(now).execute(db).await?;
            let row = sql_query(format!("SELECT {ORCHESTRATOR_RUN_COLUMNS} FROM hagency_agent_v1.orchestrator_runs WHERE room_id=$1 AND thread_root=$2"))
                .bind::<Text,_>(&init.room_id).bind::<Text,_>(&init.thread_root).get_result::<OrchestratorRunRow>(db).await.optional()?;
            // Nothing in this thread: the insert met another open run of the same task in the Room.
            let Some(row) = row else { return Err(Error::Conflict("orchestrator_task_in_use")) };
            let run = row.into_run()?;
            if run.init != *init { return Err(Error::Conflict("orchestrator_thread_in_use")); }
            Ok(run)
        }).await
    }
    pub(crate) async fn orchestrator_run(&self, id: &str) -> Result<Option<OrchestratorRun>> {
        self.db.read_transaction(async |db: &mut AsyncPgConnection| {
            let row = sql_query(format!("SELECT {ORCHESTRATOR_RUN_COLUMNS} FROM hagency_agent_v1.orchestrator_runs WHERE id=$1"))
                .bind::<Text,_>(id).get_result::<OrchestratorRunRow>(db).await.optional()?;
            row.map(OrchestratorRunRow::into_run).transpose()
        }).await
    }
    /// Page through unfinished runs in stable order, even when the preceding run has finished.
    pub(crate) async fn active_orchestrator_runs(
        &self,
        after: &str,
        limit: i64,
    ) -> Result<Vec<OrchestratorRun>> {
        self.db.read_transaction(async |db: &mut AsyncPgConnection| {
            let rows = sql_query(format!("SELECT {ORCHESTRATOR_RUN_COLUMNS} FROM hagency_agent_v1.orchestrator_runs WHERE state->>'kind' NOT IN ('completed','failed') AND id > $2 ORDER BY id LIMIT $1"))
                .bind::<BigInt,_>(limit).bind::<Text,_>(after).load::<OrchestratorRunRow>(db).await?;
            rows.into_iter().map(OrchestratorRunRow::into_run).collect()
        }).await
    }
    /// Saves the next state only if nobody saved since `revision` was read.
    pub(crate) async fn save_orchestrator_run(
        &self,
        id: &str,
        revision: i64,
        update: &OrchestratorRunUpdate<'_>,
        now: i64,
    ) -> Result<i64> {
        let state = update.state.to_json().to_string();
        if !update.pending_events.is_array() {
            return Err(Error::Invalid("invalid_orchestrator_events"));
        }
        self.db.write_transaction(async |db: &mut AsyncPgConnection| {
            let saved = sql_query("UPDATE hagency_agent_v1.orchestrator_runs SET state=$3::jsonb,dispatch_id=$4,handoff=$5,pending_events=$6::jsonb,revision=revision+1,updated_at_ms=$7 WHERE id=$1 AND revision=$2")
                .bind::<Text,_>(id).bind::<BigInt,_>(revision).bind::<Text,_>(&state).bind::<Nullable<Text>,_>(update.dispatch_id)
                .bind::<Nullable<Text>,_>(update.handoff).bind::<Text,_>(update.pending_events.to_string()).bind::<BigInt,_>(now)
                .execute(db).await?;
            if saved == 0 { return Err(Error::Conflict("orchestrator_run_revision_changed")); }
            Ok(revision + 1)
        }).await
    }
    /// Rebinds one role of a run a Human holds, so the next dispatch of that role goes to `binding`.
    pub(crate) async fn rebind_orchestrator_role(
        &self,
        id: &str,
        revision: i64,
        role: &str,
        binding: &str,
        now: i64,
    ) -> Result<i64> {
        if !ORCHESTRATOR_ROLES.contains(&role) {
            return Err(Error::Invalid("orchestrator_role"));
        }
        self.db.write_transaction(async |db: &mut AsyncPgConnection| {
            let saved = sql_query("UPDATE hagency_agent_v1.orchestrator_runs SET bindings=jsonb_set(bindings, ARRAY[$3], to_jsonb($4::text)),revision=revision+1,updated_at_ms=$5 WHERE id=$1 AND revision=$2 AND state->>'kind'='manual_intervention'")
                .bind::<Text,_>(id).bind::<BigInt,_>(revision).bind::<Text,_>(role).bind::<Text,_>(binding).bind::<BigInt,_>(now)
                .execute(db).await?;
            if saved == 0 { return Err(Error::Conflict("orchestrator_run_revision_changed")); }
            Ok(revision + 1)
        }).await
    }
    /// Marks the pending journal entries of `revision` as written. Leaves the revision unchanged; does
    /// nothing if the run has moved on.
    pub(crate) async fn clear_orchestrator_events(&self, id: &str, revision: i64) -> Result<()> {
        self.db.write_transaction(async |db: &mut AsyncPgConnection| {
            sql_query("UPDATE hagency_agent_v1.orchestrator_runs SET pending_events='[]'::jsonb WHERE id=$1 AND revision=$2")
                .bind::<Text,_>(id).bind::<BigInt,_>(revision).execute(db).await?;
            Ok(())
        }).await
    }
    /// Keeps a `/gitfab` message for the orchestrator. Idempotent by event ID.
    pub(crate) async fn record_orchestrator_command(
        &self,
        event: &RoutedEvent,
        received_at_ms: i64,
    ) -> Result<()> {
        matrix_id(&event.event_id, '$')?;
        matrix_id(&event.room_id, '!')?;
        matrix_id(&event.sender_mxid, '@')?;
        self.db.write_transaction(async |db: &mut AsyncPgConnection| {
            sql_query("INSERT INTO hagency_agent_v1.orchestrator_commands(event_id,room_id,thread_root,sender_mxid,body,received_at_ms) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT (event_id) DO NOTHING")
                .bind::<Text,_>(&event.event_id).bind::<Text,_>(&event.room_id).bind::<Nullable<Text>,_>(event.thread_root.as_deref())
                .bind::<Text,_>(&event.sender_mxid).bind::<Text,_>(&event.body).bind::<BigInt,_>(received_at_ms)
                .execute(db).await?;
            Ok(())
        }).await
    }
    /// Commands not yet handled, oldest first.
    pub(crate) async fn pending_orchestrator_commands(
        &self,
        limit: i64,
    ) -> Result<Vec<OrchestratorCommand>> {
        self.db.read_transaction(async |db: &mut AsyncPgConnection| {
            Ok(sql_query("SELECT event_id,room_id,thread_root,sender_mxid,body FROM hagency_agent_v1.orchestrator_commands WHERE outcome IS NULL ORDER BY received_at_ms,event_id LIMIT $1")
                .bind::<BigInt,_>(limit).load::<OrchestratorCommand>(db).await?)
        }).await
    }
    /// Records how a command ended; a handled command is never taken again.
    pub(crate) async fn finish_orchestrator_command(
        &self,
        event_id: &str,
        outcome: &str,
        now: i64,
    ) -> Result<()> {
        self.db.write_transaction(async |db: &mut AsyncPgConnection| {
            sql_query("UPDATE hagency_agent_v1.orchestrator_commands SET outcome=$2,handled_at_ms=$3 WHERE event_id=$1 AND outcome IS NULL")
                .bind::<Text,_>(event_id).bind::<Text,_>(outcome).bind::<BigInt,_>(now).execute(db).await?;
            Ok(())
        }).await
    }
    /// The run of a task thread, if any.
    pub(crate) async fn orchestrator_run_in_thread(
        &self,
        room_id: &str,
        thread_root: &str,
    ) -> Result<Option<OrchestratorRun>> {
        self.db.read_transaction(async |db: &mut AsyncPgConnection| {
            let row = sql_query(format!("SELECT {ORCHESTRATOR_RUN_COLUMNS} FROM hagency_agent_v1.orchestrator_runs WHERE room_id=$1 AND thread_root=$2"))
                .bind::<Text,_>(room_id).bind::<Text,_>(thread_root).get_result::<OrchestratorRunRow>(db).await.optional()?;
            row.map(OrchestratorRunRow::into_run).transpose()
        }).await
    }
    /// Pool Agents serving a Room: (assignment id, Agent id, puppet MXID). Only verified memberships of
    /// assignments that are still pending native execution.
    pub(crate) async fn shared_room_agents(
        &self,
        room_id: &str,
    ) -> Result<Vec<(String, String, String)>> {
        #[derive(diesel::QueryableByName)]
        struct Row {
            #[diesel(sql_type = Text)]
            assignment_id: String,
            #[diesel(sql_type = Text)]
            agent_id: String,
            #[diesel(sql_type = Text)]
            puppet_mxid: String,
        }
        matrix_id(room_id, '!')?;
        self.db.read_transaction(async |db: &mut AsyncPgConnection| {
            let rows = sql_query("SELECT DISTINCT m.assignment_id,m.agent_id,m.puppet_mxid FROM hagency_agent_v1.shared_room_memberships m JOIN hagency_agent_v1.management_shared_assignments a ON a.id=m.assignment_id WHERE m.room_id=$1 AND m.state='matrix_verified' AND a.state='pending_native' ORDER BY m.assignment_id")
                .bind::<Text,_>(room_id).load::<Row>(db).await?;
            Ok(rows.into_iter().map(|r| (r.assignment_id, r.agent_id, r.puppet_mxid)).collect())
        }).await
    }
    /// The Matrix IDs of an Agent's owner and, for a pool Agent, of the owner whose resource executes it,
    /// for the binding (`bnd_…`) or pool assignment (`mas_…`) a run names. `None` when it is unknown.
    pub(crate) async fn agent_owners(
        &self,
        binding: &str,
    ) -> Result<Option<(String, Option<String>)>> {
        if !binding.starts_with("mas_") {
            return match self.binding_scope(binding).await {
                Ok(scope) => Ok(Some((scope.owner_mxid, None))),
                Err(Error::NotFound(_)) => Ok(None),
                Err(e) => Err(e),
            };
        }
        #[derive(diesel::QueryableByName)]
        struct Row {
            #[diesel(sql_type = Text)]
            owner: String,
            #[diesel(sql_type = Text)]
            executor: String,
        }
        self.db.read_transaction(async |db: &mut AsyncPgConnection| {
            let row = sql_query("SELECT mu.mxid AS owner,eu.mxid AS executor FROM hagency_agent_v1.management_shared_assignments a JOIN hagency_agent_v1.users mu ON mu.id=a.manager_user_id JOIN hagency_agent_v1.users eu ON eu.id=a.executor_owner_user_id WHERE a.id=$1")
                .bind::<Text,_>(binding).get_result::<Row>(db).await.optional()?;
            Ok(row.map(|r| (r.owner, Some(r.executor))))
        }).await
    }
    /// What became of a stage message admitted for a pool Agent, read from its work item (and reply) or,
    /// before a work item exists, from its durable intake row. `None` when nothing was recorded.
    pub(crate) async fn shared_dispatch(
        &self,
        assignment_id: &str,
        event_id: &str,
    ) -> Result<Option<crate::orchestrator_flow::DispatchRow>> {
        #[derive(diesel::QueryableByName)]
        struct Row {
            #[diesel(sql_type = Nullable<Text>)]
            work_state: Option<String>,
            #[diesel(sql_type = Nullable<Text>)]
            reply_state: Option<String>,
            #[diesel(sql_type = Nullable<Text>)]
            reply_body: Option<String>,
            #[diesel(sql_type = Nullable<Text>)]
            intake_state: Option<String>,
        }
        self.db.read_transaction(async |db: &mut AsyncPgConnection| {
            let r = sql_query("SELECT w.state AS work_state,rp.state AS reply_state,rp.content::jsonb->>'body' AS reply_body,(SELECT q.state FROM hagency_agent_v1.management_shared_intake q WHERE q.assignment_id=$1 AND q.event_id=$2) AS intake_state FROM (SELECT 1) one LEFT JOIN LATERAL (SELECT w.id,w.state FROM hagency_agent_v1.management_shared_work w JOIN hagency_agent_v1.management_shared_runtimes r ON r.id=w.runtime_id WHERE r.assignment_id=$1 AND w.event_id=$2 ORDER BY w.created_at_ms DESC,w.id DESC LIMIT 1) w ON true LEFT JOIN hagency_agent_v1.management_shared_replies rp ON rp.work_id=w.id")
                .bind::<Text,_>(assignment_id).bind::<Text,_>(event_id).get_result::<Row>(db).await?;
            Ok(crate::orchestrator_flow::shared_row(r.work_state.as_deref(), r.reply_state.as_deref(), r.reply_body, r.intake_state.as_deref()))
        }).await
    }
    /// The active Project a registered Room belongs to.
    pub(crate) async fn room_project(&self, room_id: &str) -> Result<Option<String>> {
        Ok(self.gitfab_room_scope(room_id).await?.map(|(id, _)| id))
    }
    pub(crate) async fn gitfab_room_scope(
        &self,
        room_id: &str,
    ) -> Result<Option<(String, String)>> {
        #[derive(diesel::QueryableByName)]
        struct Row {
            #[diesel(sql_type = Text)]
            project_id: String,
            #[diesel(sql_type = Text)]
            space_id: String,
        }
        self.db.read_transaction(async |db: &mut AsyncPgConnection| {
            // Room commands have no explicit project. Never pick an arbitrary
            // repository when several active projects share this room.
            let mut rows = sql_query("SELECT r.project_id,p.space_id FROM hagency_agent_v1.rooms r JOIN hagency_agent_v1.projects p ON p.id=r.project_id WHERE r.room_id=$1 AND r.active AND p.active LIMIT 2")
                .bind::<Text,_>(room_id).load::<Row>(db).await?;
            if rows.len() > 1 { return Err(Error::Conflict("ambiguous_gitfab_project")); }
            Ok(rows.pop().map(|r| (r.project_id,r.space_id)))
        }).await
    }
    /// The recorded state of one dispatch and its reply, for the orchestrator to map to an outcome.
    pub(crate) async fn orchestrated_dispatch(
        &self,
        dispatch_id: &str,
    ) -> Result<Option<crate::orchestrator_flow::DispatchRow>> {
        #[derive(diesel::QueryableByName)]
        struct Row {
            #[diesel(sql_type = Text)]
            state: String,
            #[diesel(sql_type = Nullable<Text>)]
            outcome: Option<String>,
            #[diesel(sql_type = Nullable<Text>)]
            reply_state: Option<String>,
            #[diesel(sql_type = Bool)]
            reply_blocked: bool,
            #[diesel(sql_type = Nullable<Text>)]
            reply_body: Option<String>,
        }
        self.db.read_transaction(async |db: &mut AsyncPgConnection| {
            let row = sql_query("SELECT e.state,e.outcome,r.state AS reply_state,COALESCE(r.delivery_blocked,false) AS reply_blocked,r.body AS reply_body FROM hagency_agent_v1.owner_events e LEFT JOIN hagency_agent_v1.reply_outbox r ON r.owner_event_id=e.id WHERE e.id=$1")
                .bind::<Text,_>(dispatch_id).get_result::<Row>(db).await.optional()?;
            Ok(row.map(|r| crate::orchestrator_flow::DispatchRow {
                state: r.state, outcome: r.outcome, reply_state: r.reply_state, reply_blocked: r.reply_blocked, reply_body: r.reply_body,
            }))
        }).await
    }
    /// Records that `event_id` is the orchestrator's stage message for `binding`. Idempotent.
    pub(crate) async fn register_orchestrated_stage(
        &self,
        binding: &str,
        event_id: &str,
        stage: &OrchestratedStage,
        now: i64,
    ) -> Result<()> {
        key(binding)?;
        matrix_id(event_id, '$')?;
        let OrchestratedStage {
            run_id,
            stage,
            round,
            attempt,
        } = stage;
        self.db.write_transaction(async |db: &mut AsyncPgConnection| {
            sql_query("INSERT INTO hagency_agent_v1.orchestrator_stage_events(binding_id,event_id,run_id,stage,round,attempt,created_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING")
                .bind::<Text,_>(binding).bind::<Text,_>(event_id).bind::<Text,_>(run_id).bind::<Text,_>(*stage)
                .bind::<Integer,_>(*round).bind::<Integer,_>(*attempt).bind::<BigInt,_>(now)
                .execute(db).await?;
            Ok(())
        }).await
    }
    /// `confirmed`: the executor holding the Agent's Matrix device has decrypted
    /// this encrypted event and reported who it addresses.
    async fn ingest_routed_confirmed(
        &self,
        binding: &str,
        event: RoutedEvent,
        f: &DeliveryFacts,
        received_at_ms: i64,
        now: i64,
        confirmed: bool,
    ) -> Result<RouteResult> {
        let admission = if confirmed {
            Admission::Confirmed
        } else {
            Admission::Routed
        };
        self.ingest_routed_inner(binding, event, f, received_at_ms, now, admission)
            .await
    }
    async fn ingest_routed_inner(
        &self,
        binding: &str,
        event: RoutedEvent,
        f: &DeliveryFacts,
        received_at_ms: i64,
        now: i64,
        admission: Admission,
    ) -> Result<RouteResult> {
        let confirmed = admission == Admission::Confirmed;
        let orchestrated = admission == Admission::Orchestrated;
        self.observe_delivery_authority(None, binding, &event.sender_mxid, None, f, now)
            .await?;
        key(binding)?;
        matrix_id(&event.event_id, '$')?;
        matrix_id(&event.room_id, '!')?;
        matrix_id(&event.sender_mxid, '@')?;
        if !event.encrypted {
            message(&event.body, self.limits.max_message_bytes)?;
        } else if !event.body.is_empty() {
            return Err(Error::Invalid("invalid_message_body"));
        }
        // Encrypted prompts need matching Room encryption. The executor
        // decrypts with the Agent's device and confirms group addressing.
        // Plaintext in an encrypted Room is never a canonical prompt.
        if event.encrypted != f.encrypted {
            return Err(Error::Conflict("encrypted_room_requires_client_crypto"));
        }
        if event.is_edit {
            return Ok(RouteResult::Ignored);
        }
        let digest =
            hash(&serde_json::to_string(&event).map_err(|_| Error::Invalid("invalid_event"))?);
        self.db.write_transaction(async |db:&mut AsyncPgConnection| {
            let now=Self::clock(db,now).await?;let scope=Self::scope(db,binding).await?;
            if received_at_ms < 0 { return Err(Error::Invalid("invalid_event_received_time")); }
            if received_at_ms > now { return Err(Error::Unavailable("event_received_clock_changed")); }
            if received_at_ms <= now.saturating_sub(self.limits.event_ttl_ms) { return Err(Error::Conflict("event_expired")); }
            self.expire_pending(db,&scope.owner_user_id,self.limits.event_ttl_ms,now).await?;
            pause_notices::routing_facts(&scope,&event.sender_mxid,f,now)?;if event.room_id!=scope.room_id {return Err(Error::Unauthorized("event_room_mismatch"));}
            let existing={
                use crate::schema::agent_tables::owner_events as q;
                let params = (binding, &event.event_id);
                q::table
                    .select((q::id, q::digest))
                    .filter(((q::binding_id).eq(&params.0)).and((q::event_id).eq(&params.1)))
                    .get_result::<Existing>(db)
                    .await
            }.optional()?;
            if let Some(old)=existing {if old.digest!=digest && !(event.encrypted && !confirmed) {return Err(Error::Conflict("event_payload_changed"));}return Ok(RouteResult::Duplicate{dispatch_id:old.id});}
            if let Some(duplicate)=Self::existing_pause_notice(db,binding,&event.event_id,&digest).await? {return Ok(duplicate);}
            let puppet_sender=sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.agents WHERE puppet_mxid=$1) AS matched").bind::<Text,_>(&event.sender_mxid).get_result::<Flag>(db).await?;
            if puppet_sender.matched || event.sender_mxid.starts_with("@_hagency_") {return Ok(RouteResult::Ignored);}
            if event.encrypted && (f.requires_mention || event.sender_mxid != scope.owner_mxid) && !confirmed {
                sql_query("DELETE FROM hagency_agent_v1.personal_e2ee_candidates WHERE binding_id=$1 AND received_at_ms<=$2").bind::<Text,_>(binding).bind::<BigInt,_>(now-self.limits.event_ttl_ms).execute(db).await?;
                if sql_query("SELECT count(*)>=10000 AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.personal_e2ee_candidates WHERE binding_id=$1 AND event_id=$2) AS matched FROM hagency_agent_v1.personal_e2ee_candidates WHERE binding_id=$1").bind::<Text,_>(binding).bind::<Text,_>(&event.event_id).get_result::<Flag>(db).await?.matched {return Err(Error::Unavailable("encrypted_candidate_capacity"));}
                let payload=serde_json::to_string(&event).map_err(|_|Error::Invalid("invalid_event"))?;
                sql_query("INSERT INTO hagency_agent_v1.personal_e2ee_candidates(binding_id,event_id,payload,received_at_ms) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING").bind::<Text,_>(binding).bind::<Text,_>(&event.event_id).bind::<Text,_>(payload).bind::<BigInt,_>(received_at_ms).execute(db).await?;
                return Ok(RouteResult::Ignored);
            }
            if orchestrated {
                let registered=sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.orchestrator_stage_events WHERE binding_id=$1 AND event_id=$2) AS matched")
                    .bind::<Text,_>(binding).bind::<Text,_>(&event.event_id).get_result::<Flag>(db).await?;
                if !registered.matched {return Err(Error::Unauthorized("orchestrator_stage_unregistered"));}
            } else if (f.requires_mention || event.sender_mxid != scope.owner_mxid)
                && !event.mentioned_mxids.contains(&scope.puppet_mxid) {
                return Ok(RouteResult::Ignored);
            }
            if scope.service_paused {
                return self.queue_pause_notice(db,&scope,&event,&digest,received_at_ms,now).await;
            }
            let count=sql_query("SELECT count(*) AS total FROM hagency_agent_v1.owner_events WHERE owner_user_id=$1 AND state IN ('pending','offered','acknowledged','running','unknown','encrypted_pending','encrypted_offered','encrypted_acknowledged','encrypted_running','encrypted_unknown')").bind::<Text,_>(&scope.owner_user_id).get_result::<Count>(db).await?;
            if count.total>=self.limits.max_owner_events {return Err(Error::Unavailable("owner_queue_full"));}
            // A top-level owner DM uses its immutable Room ID as the context key.
            // Explicit Matrix threads and Project messages retain event roots.
            // Existing queued/outbox roots are never reinterpreted on replay.
            let root=match event.thread_root.as_deref() {
                Some(root)=>{matrix_id(root,'$')?;root},
                None if scope.space_id.is_empty()=>&event.room_id,
                None=>&event.event_id,
            };
            let id=format!("evt_{}",entity_id()?);
            {
                use crate::schema::agent_tables::owner_events as q;
                let params = (
                    &id,
                    binding,
                    &scope.agent_id,
                    &scope.owner_user_id,
                    &event.event_id,
                    &event.room_id,
                    &event.sender_mxid,
                    root,
                    &event.body,
                    digest,
                    scope.binding_generation,
                    received_at_ms,
                );
                diesel::insert_into(q::table)
                    .values((
                        q::id.eq(&params.0),
                        q::binding_id.eq(&params.1),
                        q::agent_id.eq(&params.2),
                        q::owner_user_id.eq(&params.3),
                        q::event_id.eq(&params.4),
                        q::room_id.eq(&params.5),
                        q::requester_mxid.eq(&params.6),
                        q::thread_root.eq(&params.7),
                        q::body.eq(&params.8),
                        q::digest.eq(&params.9),
                        q::binding_generation.eq(&params.10),
                        q::state.eq("pending"),
                        q::created_at_ms.eq(&params.11),
                    ))
                    .execute(db)
                    .await
            }?;
            {
                use crate::schema::agent_tables::agent_threads as q;
                let params = (binding, root);
                diesel::insert_into(q::table)
                    .values((q::binding_id.eq(&params.0), q::thread_root.eq(&params.1)))
                    .on_conflict_do_nothing()
                    .execute(db)
                    .await
            }?;
            crate::database::wake_after_commit(&self.wakeups.request_notices);
            Ok(RouteResult::Queued{dispatch_id:id})
        }).await
    }
    /// Host gateway discovery: these headers are not an authorization to expose
    /// message bodies. Fetch current membership facts, then call claim_event.
    pub async fn event_candidates(
        &self,
        p: &Principal,
        reference: &LeaseRef,
        limit: usize,
        now: i64,
    ) -> Result<Vec<EventHeader>> {
        self.event_candidates_scoped(p, reference, None, limit, now)
            .await
    }
    pub async fn event_candidates_for_binding(
        &self,
        p: &Principal,
        reference: &LeaseRef,
        binding: &str,
        limit: usize,
        now: i64,
    ) -> Result<Vec<EventHeader>> {
        key(binding)?;
        self.event_candidates_scoped(p, reference, Some(binding), limit, now)
            .await
    }
    async fn event_candidates_scoped(
        &self,
        p: &Principal,
        reference: &LeaseRef,
        binding: Option<&str>,
        limit: usize,
        now: i64,
    ) -> Result<Vec<EventHeader>> {
        if limit == 0 || limit > self.limits.max_batch {
            return Err(Error::Invalid("invalid_batch_limit"));
        }
        let authorize = async |db: &mut AsyncPgConnection| {
            let (now, _) = Self::authenticate_device(db, p, now).await?;
            Self::lease(db, p, reference, now).await?;
            Self::agent_active(db, p, &reference.agent_id).await?;
            if let Some(binding) = binding {
                let scope = Self::scope(db, binding).await?;
                if scope.owner_user_id != p.user_id
                    || scope.agent_id != reference.agent_id
                    || !scope.active
                {
                    return Err(Error::Unauthorized("dispatch_scope_revoked"));
                }
            }
            Ok::<_, Error>(now)
        };
        let candidates = async |db: &mut AsyncPgConnection, now: i64| {
            Ok(sql_query("SELECT e.id,e.binding_id,e.event_id,e.room_id,e.requester_mxid,e.thread_root FROM hagency_agent_v1.owner_events e JOIN hagency_agent_v1.bindings b ON b.id=e.binding_id WHERE e.owner_user_id=$1 AND e.agent_id=$2 AND e.state IN ('pending','offered','acknowledged') AND e.binding_generation=b.generation AND b.state='active' AND e.created_at_ms>$4 AND ($5::text IS NULL OR e.binding_id=$5) ORDER BY e.created_at_ms,e.id LIMIT $3").bind::<Text,_>(&p.user_id).bind::<Text,_>(&reference.agent_id).bind::<BigInt,_>(limit as i64).bind::<BigInt,_>(now.saturating_sub(self.limits.event_ttl_ms)).bind::<Nullable<Text>,_>(binding).load(db).await?)
        };
        let fresh = self.db.read_transaction(async |db| {
            let now = authorize(db).await?;
            let expired = sql_query(format!("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.owner_events WHERE {EXPIRABLE_EVENTS}) AS matched"))
                .bind::<BigInt,_>(now.saturating_sub(self.limits.event_ttl_ms)).bind::<Text,_>(&p.user_id).get_result::<Flag>(db).await?;
            if expired.matched { return Ok(None); }
            candidates(db, now).await.map(Some)
        }).await?;
        if let Some(events) = fresh {
            return Ok(events);
        }
        self.db
            .write_transaction(async |db| {
                let now = authorize(db).await?;
                self.expire_pending(db, &p.user_id, self.limits.event_ttl_ms, now)
                    .await?;
                candidates(db, now).await
            })
            .await
    }
    async fn dispatch(db: &mut AsyncPgConnection, p: &Principal, id: &str) -> Result<Dispatch> {
        {
            use crate::schema::agent_tables::owner_events as q;
            let params = (id, &p.user_id);
            q::table
                .select((
                    q::id,
                    q::binding_id,
                    q::agent_id,
                    q::event_id,
                    q::room_id,
                    q::requester_mxid,
                    q::thread_root,
                    q::body,
                    q::state,
                    q::binding_generation,
                    q::dispatch_epoch,
                    q::dispatch_device_id,
                    q::execution_id,
                    q::outcome,
                ))
                .filter(((q::id).eq(&params.0)).and((q::owner_user_id).eq(&params.1)))
                .get_result(db)
                .await
        }
        .map_err(unauthorized)
    }
    async fn dispatch_scope(
        db: &mut AsyncPgConnection,
        p: &Principal,
        reference: &LeaseRef,
        event: &Dispatch,
        f: &DeliveryFacts,
        now: i64,
    ) -> Result<RoutingScope> {
        Self::lease(db, p, reference, now).await?;
        let scope = Self::scope(db, &event.binding_id).await?;
        if scope.owner_user_id != p.user_id
            || event.agent_id != reference.agent_id
            || event.binding_generation != scope.binding_generation
        {
            return Err(Error::Unauthorized("dispatch_scope_revoked"));
        }
        if event.state.starts_with("encrypted_") {
            return Err(Error::Conflict(
                "encrypted_dispatch_requires_ciphertext_api",
            ));
        }
        // The executor holds the Agent's Matrix device, so an encrypted Room
        // is accepted as it is; only what the server itself sends stays plaintext.
        facts_in_room(&scope, &event.requester_mxid, f, now)?;
        Ok(scope)
    }
    pub async fn claim_event(
        &self,
        p: &Principal,
        reference: &LeaseRef,
        id: &str,
        f: &DeliveryFacts,
        now: i64,
    ) -> Result<Dispatch> {
        self.observe_event_authority(p, id, f, now).await?;
        key(id)?;
        self.db.write_transaction(async |db:&mut AsyncPgConnection| {
            let (now,_)=Self::authenticate(db,p,now).await?;let event=Self::dispatch(db,p,id).await?;Self::dispatch_scope(db,p,reference,&event,f,now).await?;
            Self::event_unexpired(db,id,self.limits.event_ttl_ms,now).await?;
            if event.state=="pending" {sql_query("UPDATE hagency_agent_v1.owner_events SET state='offered',dispatch_epoch=$1,dispatch_device_id=$2,execution_id=NULL WHERE id=$3").bind::<BigInt,_>(reference.epoch).bind::<Text,_>(device(p)?.0).bind::<Text,_>(id).execute(db).await?;}
            else if !matches!(event.state.as_str(),"offered"|"acknowledged")||event.dispatch_epoch!=Some(reference.epoch)||event.dispatch_device_id.as_deref()!=Some(device(p)?.0) {return Err(Error::Conflict("dispatch_not_claimable"));}
            Self::dispatch(db,p,id).await
        }).await
    }
    /// Called only after client has durably committed this event into its inbox.
    pub async fn acknowledge(
        &self,
        p: &Principal,
        reference: &LeaseRef,
        id: &str,
        now: i64,
    ) -> Result<()> {
        self.db
            .write_transaction(async |db: &mut AsyncPgConnection| {
                let (now, _) = Self::authenticate(db, p, now).await?;
                Self::lease(db, p, reference, now).await?;
                Self::event_unexpired(db, id, self.limits.event_ttl_ms, now).await?;
                let e = Self::dispatch(db, p, id).await?;
                fenced(&e, p, reference)?;
                let scope = Self::scope(db, &e.binding_id).await?;
                if !scope.active || scope.binding_generation != e.binding_generation {
                    return Err(Error::Unauthorized("dispatch_scope_revoked"));
                }
                if e.state.starts_with("encrypted_") {
                    return Err(Error::Conflict(
                        "encrypted_dispatch_requires_ciphertext_api",
                    ));
                }
                if e.state == "acknowledged" {
                    return Ok(());
                }
                if e.state != "offered" {
                    return Err(Error::Conflict("dispatch_not_offered"));
                }
                sql_query(
                    "UPDATE hagency_agent_v1.owner_events SET state='acknowledged' WHERE id=$1",
                )
                .bind::<Text, _>(id)
                .execute(db)
                .await?;
                Ok(())
            })
            .await
    }
    /// Persist the execution identity before any model/tool call. Repeated same
    /// execution ID resumes an existing attempt; it never authorizes another run.
    pub async fn start_execution(
        &self,
        p: &Principal,
        reference: &LeaseRef,
        id: &str,
        execution_id: &str,
        f: &DeliveryFacts,
        now: i64,
    ) -> Result<ExecutionStart> {
        self.observe_event_authority(p, id, f, now).await?;
        key(execution_id)?;
        self.db.write_transaction(async |db:&mut AsyncPgConnection| {
            let (now,_)=Self::authenticate(db,p,now).await?;let e=Self::dispatch(db,p,id).await?;Self::dispatch_scope(db,p,reference,&e,f,now).await?;fenced(&e,p,reference)?;
            if e.state=="running"&&e.execution_id.as_deref()==Some(execution_id) {return Ok(ExecutionStart{dispatch:e,newly_started:false,room_context:None});}
            Self::event_unexpired(db,id,self.limits.event_ttl_ms,now).await?;
            if e.state!="acknowledged" {return Err(Error::Conflict("dispatch_not_acknowledged"));}
            let reused=sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.owner_events WHERE agent_id=$1 AND execution_id=$2) AS matched").bind::<Text,_>(&e.agent_id).bind::<Text,_>(execution_id).get_result::<Flag>(db).await?;if reused.matched {return Err(Error::Conflict("execution_id_reused"));}
            {
                use crate::schema::agent_tables::owner_events as q;
                let params = (execution_id, id);
                diesel::update(q::table)
                    .filter((q::id).eq(&params.1))
                    .set((q::state.eq("running"), q::execution_id.eq(&params.0)))
                    .execute(db)
                    .await
            }?;Ok(ExecutionStart{dispatch:Self::dispatch(db,p,id).await?,newly_started:true,room_context:None})
        }).await
    }
    /// Fresh execution authority check immediately before a host tool. It grants
    /// no start/replay and carries no model, filesystem or local approval policy.
    pub async fn authorize_tool_execution(
        &self,
        p: &Principal,
        reference: &LeaseRef,
        id: &str,
        execution_id: &str,
        f: &DeliveryFacts,
        now: i64,
    ) -> Result<Dispatch> {
        self.observe_event_authority(p, id, f, now).await?;
        key(execution_id)?;
        self.db
            .write_transaction(async |db: &mut AsyncPgConnection| {
                let (now, _) = Self::authenticate(db, p, now).await?;
                let event = Self::dispatch(db, p, id).await?;
                Self::dispatch_scope(db, p, reference, &event, f, now).await?;
                fenced(&event, p, reference)?;
                if event.state != "running" || event.execution_id.as_deref() != Some(execution_id) {
                    return Err(Error::Conflict("execution_not_running"));
                }
                Self::event_unexpired(db, id, self.limits.event_ttl_ms, now).await?;
                let current = Self::clock(db, now).await?;
                Self::lease(db, p, reference, current).await?;
                Ok(event)
            })
            .await
    }
    /// Completes a rejected/failed/interrupted run. Server status notices provide
    /// feedback without fabricating model output or replaying side effects.
    pub async fn finish_without_reply(
        &self,
        p: &Principal,
        reference: &LeaseRef,
        id: &str,
        execution_id: &str,
        outcome: &str,
        now: i64,
    ) -> Result<()> {
        if !matches!(outcome, "rejected" | "failed" | "unknown") {
            return Err(Error::Invalid("invalid_execution_outcome"));
        }
        self.db
            .write_transaction(async |db: &mut AsyncPgConnection| {
                let (now, _) = Self::authenticate(db, p, now).await?;
                Self::lease(db, p, reference, now).await?;
                let e = Self::dispatch(db, p, id).await?;
                fenced(&e, p, reference)?;
                let scope = Self::scope(db, &e.binding_id).await?;
                if !scope.active || scope.binding_generation != e.binding_generation {
                    return Err(Error::Unauthorized("dispatch_scope_revoked"));
                }
                if e.execution_id.is_none() {
                    // A lost Start RPC may never have reached us. The current fenced
                    // device can retire its offer, without fabricating a started run.
                    if e.state == "cancelled" && e.outcome.as_deref() == Some(outcome) {
                        return Ok(());
                    }
                    if !matches!(e.state.as_str(), "offered" | "acknowledged") {
                        return Err(Error::Conflict("execution_not_running"));
                    }
                    {
                        use crate::schema::agent_tables::owner_events as q;
                        let params = (outcome, id);
                        diesel::update(q::table)
                            .filter((q::id).eq(&params.1))
                            .set((q::state.eq("cancelled"), q::outcome.eq(&params.0)))
                            .execute(db)
                            .await
                    }?;
                    crate::database::wake_after_commit(&self.wakeups.request_notices);
                    return Ok(());
                }
                if matches!(e.state.as_str(), "completed" | "unknown")
                    && e.execution_id.as_deref() == Some(execution_id)
                    && e.outcome.as_deref() == Some(outcome)
                {
                    return Ok(());
                }
                if e.state != "running" || e.execution_id.as_deref() != Some(execution_id) {
                    return Err(Error::Conflict("execution_not_running"));
                }
                {
                    use crate::schema::agent_tables::owner_events as q;
                    let params = (
                        if outcome == "unknown" {
                            "unknown"
                        } else {
                            "completed"
                        },
                        outcome,
                        id,
                    );
                    diesel::update(q::table)
                        .filter((q::id).eq(&params.2))
                        .set((q::state.eq(&params.0), q::outcome.eq(&params.1)))
                        .execute(db)
                        .await
                }?;
                crate::database::wake_after_commit(&self.wakeups.request_notices);
                Ok(())
            })
            .await
    }
    pub async fn submit_reply(
        &self,
        p: &Principal,
        reference: &LeaseRef,
        request: SubmitReply,
        f: &DeliveryFacts,
        now: i64,
    ) -> Result<ReplyIntent> {
        self.observe_event_authority(p, &request.dispatch_id, f, now)
            .await?;
        key(&request.dispatch_id)?;
        key(&request.execution_id)?;
        message(&request.body, self.limits.max_message_bytes)?;
        if f.encrypted {
            return Err(Error::Conflict("encrypted_room_requires_client_crypto"));
        }
        let digest =
            hash(&serde_json::to_string(&request).map_err(|_| Error::Invalid("invalid_reply"))?);
        self.db
            .write_transaction(async |db: &mut AsyncPgConnection| {
                let (now, _) = Self::authenticate(db, p, now).await?;
                let e = Self::dispatch(db, p, &request.dispatch_id).await?;
                let scope = Self::dispatch_scope(db, p, reference, &e, f, now).await?;
                fenced(&e, p, reference)?;
                let old = Self::reply_for_event(db, &e.id).await?;
                if let Some(old) = old {
                    if old.payload_digest != digest {
                        return Err(Error::Conflict("reply_payload_changed"));
                    }
                    return Ok(old);
                }
                if e.state != "running" || e.execution_id.as_deref() != Some(&request.execution_id)
                {
                    return Err(Error::Conflict("execution_not_running"));
                }
                crate::reply_format::validate_content(&crate::workers::reply_content(
                    scope.space_id.is_empty(),
                    &scope.room_id,
                    &e.thread_root,
                    &request.body,
                ))?;
                let id = format!("rep_{}", entity_id()?);
                let txn = format!("hagency_{}", hash(&e.id));
                {
                    use crate::schema::agent_tables::reply_outbox as q;
                    let params = (
                        &id,
                        &e.id,
                        &e.agent_id,
                        &e.binding_id,
                        &p.user_id,
                        &e.room_id,
                        &scope.puppet_mxid,
                        &e.thread_root,
                        &request.body,
                        &digest,
                        &txn,
                        e.binding_generation,
                        reference.epoch,
                        now,
                    );
                    diesel::insert_into(q::table)
                        .values((
                            q::id.eq(&params.0),
                            q::owner_event_id.eq(&params.1),
                            q::agent_id.eq(&params.2),
                            q::binding_id.eq(&params.3),
                            q::owner_user_id.eq(&params.4),
                            q::room_id.eq(&params.5),
                            q::puppet_mxid.eq(&params.6),
                            q::thread_root.eq(&params.7),
                            q::body.eq(&params.8),
                            q::payload_digest.eq(&params.9),
                            q::matrix_txn_id.eq(&params.10),
                            q::binding_generation.eq(&params.11),
                            q::dispatch_epoch.eq(&params.12),
                            q::delivery_epoch.eq(&params.12),
                            q::state.eq("pending"),
                            q::created_at_ms.eq(&params.13),
                        ))
                        .execute(db)
                        .await
                }?;
                {
                    use crate::schema::agent_tables::owner_events as q;
                    let params = (&e.id,);
                    diesel::update(q::table)
                        .filter((q::id).eq(&params.0))
                        .set((q::state.eq("completed"), q::outcome.eq("replied")))
                        .execute(db)
                        .await
                }?;
                crate::database::wake_after_commit(&self.wakeups.replies);
                Self::reply(db, &id).await
            })
            .await
    }
    /// The executor already sent an encrypted reply with the Agent's own device.
    /// Record it as sent under the same dispatch, epoch and transaction ID, with
    /// no plaintext: the server never holds the decrypted conversation.
    pub async fn record_encrypted_reply(
        &self,
        p: &Principal,
        reference: &LeaseRef,
        request: EncryptedReply,
        f: &DeliveryFacts,
        now: i64,
    ) -> Result<ReplyIntent> {
        self.observe_event_authority(p, &request.dispatch_id, f, now)
            .await?;
        key(&request.dispatch_id)?;
        key(&request.execution_id)?;
        matrix_id(&request.matrix_event_id, '$')?;
        if !f.encrypted {
            return Err(Error::Conflict("encrypted_reply_requires_encrypted_room"));
        }
        let digest =
            hash(&serde_json::to_string(&request).map_err(|_| Error::Invalid("invalid_reply"))?);
        self.db.write_transaction(async |db:&mut AsyncPgConnection| {
            let (now,_)=Self::authenticate(db,p,now).await?;let e=Self::dispatch(db,p,&request.dispatch_id).await?;let scope=Self::dispatch_scope(db,p,reference,&e,f,now).await?;fenced(&e,p,reference)?;
            let old=Self::reply_for_event(db,&e.id).await?;
            if let Some(old)=old {if old.payload_digest!=digest {return Err(Error::Conflict("reply_payload_changed"));}return Ok(old);}
            if e.state!="running"||e.execution_id.as_deref()!=Some(&request.execution_id) {return Err(Error::Conflict("execution_not_running"));}
            let id=format!("rep_{}",entity_id()?);let txn=format!("hagency_{}",hash(&e.id));
            sql_query("INSERT INTO hagency_agent_v1.reply_outbox(id,owner_event_id,agent_id,binding_id,owner_user_id,room_id,puppet_mxid,thread_root,body,payload_digest,matrix_txn_id,binding_generation,dispatch_epoch,delivery_epoch,state,matrix_event_id,created_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,$8,'',$9,$10,$11,$12,$12,'sent',$13,$14)")
                .bind::<Text,_>(&id).bind::<Text,_>(&e.id).bind::<Text,_>(&e.agent_id).bind::<Text,_>(&e.binding_id).bind::<Text,_>(&p.user_id).bind::<Text,_>(&e.room_id).bind::<Text,_>(&scope.puppet_mxid).bind::<Text,_>(&e.thread_root).bind::<Text,_>(&digest).bind::<Text,_>(&txn).bind::<BigInt,_>(e.binding_generation).bind::<BigInt,_>(reference.epoch).bind::<Text,_>(&request.matrix_event_id).bind::<BigInt,_>(now).execute(db).await?;
            sql_query("UPDATE hagency_agent_v1.owner_events SET state='completed',outcome='replied' WHERE id=$1").bind::<Text,_>(&e.id).execute(db).await?;
            Self::reply(db,&id).await
        }).await
    }
    /// Explicit recovery of a locally durable known result under current authority.
    /// This never reruns execution, changes its original epoch or resolves unknown
    /// model usage/tool side effects. It does not unblock a denied Matrix delivery.
    pub async fn reconcile_known_reply(
        &self,
        p: &Principal,
        reference: &LeaseRef,
        request: SubmitReply,
        f: &DeliveryFacts,
        now: i64,
    ) -> Result<ReplyIntent> {
        self.observe_event_authority(p, &request.dispatch_id, f, now)
            .await?;
        key(&request.dispatch_id)?;
        key(&request.execution_id)?;
        message(&request.body, self.limits.max_message_bytes)?;
        if f.encrypted {
            return Err(Error::Conflict("encrypted_room_requires_client_crypto"));
        }
        let digest =
            hash(&serde_json::to_string(&request).map_err(|_| Error::Invalid("invalid_reply"))?);
        self.db.write_transaction(async |db:&mut AsyncPgConnection| {
            let (now,_)=Self::authenticate(db,p,now).await?;
            let event=Self::dispatch(db,p,&request.dispatch_id).await?;if event.outcome.as_deref()==Some("puppet_send_permission_revoked") {return Err(Error::Unauthorized("reply_delivery_permanently_blocked"));}
            let scope=Self::dispatch_scope(db,p,reference,&event,f,now).await?;
            if event.execution_id.as_deref()!=Some(&request.execution_id)||event.dispatch_epoch.is_none() {
                return Err(Error::Conflict("original_execution_mismatch"));
            }
            if let Some(old)=Self::reply_for_event(db,&event.id).await? {
                if old.payload_digest!=digest {return Err(Error::Conflict("reply_payload_changed"));}
                if old.state=="sent" {return Ok(old);}
                if old.delivery_blocked {return Err(Error::Unauthorized("reply_delivery_permanently_blocked"));}
                if old.worker_until_ms>now {return Err(Error::Conflict("reply_sender_busy"));}
                if old.state=="cancelled" && (old.worker_token.is_some()||reference.epoch<=old.delivery_epoch) {
                    return Err(Error::Conflict("reply_not_reconcilable"));
                }
                // An ambiguous historical send retains the same txn and unknown state.
                // Only a definitely unsent cancelled intent may return to pending.
                sql_query("UPDATE hagency_agent_v1.reply_outbox SET delivery_epoch=$1,state=CASE WHEN state='cancelled' THEN 'pending' WHEN state='sending' THEN 'unknown' ELSE state END WHERE id=$2")
                    .bind::<BigInt,_>(reference.epoch).bind::<Text,_>(&old.id).execute(db).await?;
                {
                    use crate::schema::agent_tables::domain_audit as q;
                    let params = (&p.user_id, &old.id, now);
                    diesel::insert_into(q::table)
                        .values((
                            q::actor_user_id.eq(&params.0),
                            q::operation.eq("device.reply.known_reconciled"),
                            q::object_id.eq(&params.1),
                            q::at_ms.eq(&params.2),
                        ))
                        .execute(db)
                        .await
                }?;
                let checked_now=Self::clock(db,now).await?;Self::lease(db,p,reference,checked_now).await?;
                crate::database::wake_after_commit(&self.wakeups.replies);
                return Self::reply(db,&old.id).await;
            }
            if event.state!="unknown" {return Err(Error::Conflict("execution_not_reconcilable"));}
            crate::reply_format::validate_content(&crate::workers::reply_content(scope.space_id.is_empty(),&scope.room_id,&event.thread_root,&request.body))?;
            let id=format!("rep_{}",entity_id()?);let txn=format!("hagency_{}",hash(&event.id));
            {
                use crate::schema::agent_tables::reply_outbox as q;
                let params = (
                    &id,
                    &event.id,
                    &event.agent_id,
                    &event.binding_id,
                    &p.user_id,
                    &event.room_id,
                    &scope.puppet_mxid,
                    &event.thread_root,
                    &request.body,
                    &digest,
                    &txn,
                    event.binding_generation,
                    event.dispatch_epoch.unwrap(),
                    reference.epoch,
                    now,
                );
                diesel::insert_into(q::table)
                    .values((
                        q::id.eq(&params.0),
                        q::owner_event_id.eq(&params.1),
                        q::agent_id.eq(&params.2),
                        q::binding_id.eq(&params.3),
                        q::owner_user_id.eq(&params.4),
                        q::room_id.eq(&params.5),
                        q::puppet_mxid.eq(&params.6),
                        q::thread_root.eq(&params.7),
                        q::body.eq(&params.8),
                        q::payload_digest.eq(&params.9),
                        q::matrix_txn_id.eq(&params.10),
                        q::binding_generation.eq(&params.11),
                        q::dispatch_epoch.eq(&params.12),
                        q::delivery_epoch.eq(&params.13),
                        q::state.eq("pending"),
                        q::created_at_ms.eq(&params.14),
                    ))
                    .execute(db)
                    .await
            }?;
            // Keep the execution unknown. Known text is not evidence resolving tool
            // effects or model accounting, and cannot start/settle that execution.
            {
                use crate::schema::agent_tables::owner_events as q;
                let params = (&event.id,);
                diesel::update(q::table)
                    .filter((q::id).eq(&params.0))
                    .set((q::outcome.eq("known_reply_reconciled"),))
                    .execute(db)
                    .await
            }?;
            {
                use crate::schema::agent_tables::domain_audit as q;
                let params = (&p.user_id, &id, now);
                diesel::insert_into(q::table)
                    .values((
                        q::actor_user_id.eq(&params.0),
                        q::operation.eq("device.reply.known_reconciled"),
                        q::object_id.eq(&params.1),
                        q::at_ms.eq(&params.2),
                    ))
                    .execute(db)
                    .await
            }?;
            let checked_now=Self::clock(db,now).await?;Self::lease(db,p,reference,checked_now).await?;
            crate::database::wake_after_commit(&self.wakeups.replies);
            Self::reply(db,&id).await
        }).await
    }
    async fn reply(db: &mut AsyncPgConnection, id: &str) -> Result<ReplyIntent> {
        sql_query("SELECT id,owner_event_id,agent_id,binding_id,owner_user_id,room_id,puppet_mxid,thread_root,body,payload_digest,matrix_txn_id,binding_generation,dispatch_epoch,delivery_epoch,state,delivery_blocked,worker_token,worker_until_ms,matrix_event_id,(SELECT requester_mxid FROM hagency_agent_v1.owner_events WHERE id=owner_event_id) AS requester_mxid FROM hagency_agent_v1.reply_outbox WHERE id=$1").bind::<Text,_>(id).get_result(db).await.map_err(unauthorized)
    }
    async fn reply_for_event(
        db: &mut AsyncPgConnection,
        event: &str,
    ) -> Result<Option<ReplyIntent>> {
        Ok(sql_query("SELECT id,owner_event_id,agent_id,binding_id,owner_user_id,room_id,puppet_mxid,thread_root,body,payload_digest,matrix_txn_id,binding_generation,dispatch_epoch,delivery_epoch,state,delivery_blocked,worker_token,worker_until_ms,matrix_event_id,(SELECT requester_mxid FROM hagency_agent_v1.owner_events WHERE id=owner_event_id) AS requester_mxid FROM hagency_agent_v1.reply_outbox WHERE owner_event_id=$1").bind::<Text,_>(event).get_result(db).await.optional()?)
    }
    /// Trusted gateway only. A proven denial permanently removes this dispatch
    /// from the delivery front; it does not revive executions or release quotas.
    pub async fn reject_event_delivery(
        &self,
        id: &str,
        f: &DeliveryFacts,
        now: i64,
    ) -> Result<bool> {
        self.db.write_transaction(async |db:&mut AsyncPgConnection| {
            let now=Self::clock(db,now).await?;
            let e={
                use crate::schema::agent_tables::owner_events as q;
                let params = (id,);
                q::table
                    .select((
                        q::id,
                        q::binding_id,
                        q::agent_id,
                        q::event_id,
                        q::room_id,
                        q::requester_mxid,
                        q::thread_root,
                        q::body,
                        q::state,
                        q::binding_generation,
                        q::dispatch_epoch,
                        q::dispatch_device_id,
                        q::execution_id,
                        q::outcome,
                    ))
                    .filter((q::id).eq(&params.0))
                    .get_result::<Dispatch>(db)
                    .await
            }.map_err(unauthorized)?;
            let scope=Self::scope(db,&e.binding_id).await?;observation(&scope,&e.requester_mxid,f,now)?;
            let denied=scope.binding_generation!=e.binding_generation||facts_in_room(&scope,&e.requester_mxid,f,now).is_err();
            if !denied||!matches!(e.state.as_str(),"pending"|"offered"|"acknowledged"|"running") {return Ok(false);}
            sql_query("UPDATE hagency_agent_v1.owner_events SET state=CASE WHEN state='running' THEN 'unknown' ELSE 'cancelled' END WHERE id=$1").bind::<Text,_>(id).execute(db).await?;
            crate::database::wake_after_commit(&self.wakeups.request_notices);
            Ok(true)
        }).await
    }
    /// Trusted sender only. Preserve unknown/sending network evidence, fixed txn,
    /// and payload, but permanently prohibit a new send after proven authority loss.
    pub async fn block_reply_delivery(
        &self,
        id: &str,
        f: &DeliveryFacts,
        now: i64,
    ) -> Result<bool> {
        self.db.write_transaction(async |db:&mut AsyncPgConnection| {
            let now=Self::clock(db,now).await?;let intent=Self::reply(db,id).await?;
            let scope=Self::scope(db,&intent.binding_id).await?;observation(&scope,&intent.requester_mxid,f,now)?;
            let denied=scope.binding_generation!=intent.binding_generation||plaintext_sendable(&scope,&intent.requester_mxid,f,now).is_err();
            if !denied||intent.state=="sent"||intent.delivery_blocked {return Ok(false);}
            sql_query("UPDATE hagency_agent_v1.reply_outbox SET delivery_blocked=true,state=CASE WHEN state='pending' THEN 'cancelled' ELSE state END WHERE id=$1").bind::<Text,_>(id).execute(db).await?;Ok(true)
        }).await
    }
    /// Trusted maintenance worker. Invalid scope cancels queued work; an already
    /// started attempt becomes unknown. Lease expiry/revocation requeues only work
    /// that has not started. Matrix membership changes are checked by gateway facts
    /// at every sensitive operation, independently of this database maintenance.
    pub async fn invalidate_stale_dispatches(&self, now: i64) -> Result<usize> {
        let now = self
            .db
            .with_connection(async |db| Self::clock(db, now).await)
            .await?;
        let expires_before = now.saturating_sub(self.limits.event_ttl_ms);
        let mut events = 0;
        events += self.clean_dispatch_batch("owner_events e", "state=CASE WHEN state LIKE 'encrypted_%' THEN 'encrypted_cancelled' ELSE 'cancelled' END, outcome='expired'",
            "e.state IN ('pending','offered','acknowledged','encrypted_pending','encrypted_offered','encrypted_acknowledged') AND e.created_at_ms<=$1", expires_before).await?;
        events += self.clean_dispatch_batch("owner_events e", "state=CASE WHEN e.state='running' THEN 'unknown' ELSE 'cancelled' END",
            "e.state IN ('pending','offered','acknowledged','running') AND (e.state='running' OR e.created_at_ms>$1) AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.bindings b JOIN hagency_agent_v1.agents a ON a.id=b.agent_id JOIN hagency_agent_v1.users u ON u.id=a.owner_user_id LEFT JOIN hagency_agent_v1.projects p ON p.id=b.project_id LEFT JOIN hagency_agent_v1.rooms r ON r.room_id=b.room_id AND r.project_id=b.project_id WHERE b.id=e.binding_id AND b.generation=e.binding_generation AND b.state='active' AND NOT b.admin_project_paused AND NOT b.admin_room_paused AND a.state='active' AND u.active AND ((b.scope_kind='project' AND a.visibility='public' AND p.active AND r.active) OR (b.scope_kind='owner_direct' AND a.owner_direct_room_id=b.room_id)))", expires_before).await?;
        events += self.clean_dispatch_batch("owner_events e", "state=CASE WHEN e.state='running' THEN 'unknown' ELSE 'pending' END",
            "e.state IN ('offered','acknowledged','running') AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.execution_leases l JOIN hagency_agent_v1.devices d ON d.id=l.device_id JOIN hagency_agent_v1.sessions s ON s.id=d.session_id WHERE l.agent_id=e.agent_id AND l.epoch=e.dispatch_epoch AND l.device_id=e.dispatch_device_id AND l.device_generation=d.generation AND d.user_id=e.owner_user_id AND s.user_id=e.owner_user_id AND NOT d.revoked AND NOT s.revoked AND s.valid_until_ms>$1 AND l.expires_at_ms>$1)", now).await?;
        self.clean_dispatch_batch("reply_outbox o", "state='cancelled'",
            "o.state='pending' AND (NOT EXISTS(SELECT 1 FROM hagency_agent_v1.bindings b JOIN hagency_agent_v1.agents a ON a.id=b.agent_id JOIN hagency_agent_v1.users u ON u.id=a.owner_user_id LEFT JOIN hagency_agent_v1.projects p ON p.id=b.project_id LEFT JOIN hagency_agent_v1.rooms r ON r.room_id=b.room_id AND r.project_id=b.project_id WHERE b.id=o.binding_id AND b.generation=o.binding_generation AND b.state='active' AND NOT b.admin_project_paused AND NOT b.admin_room_paused AND a.state='active' AND u.active AND ((b.scope_kind='project' AND a.visibility='public' AND p.active AND r.active) OR (b.scope_kind='owner_direct' AND a.owner_direct_room_id=b.room_id))) OR NOT EXISTS(SELECT 1 FROM hagency_agent_v1.execution_leases l JOIN hagency_agent_v1.agents a ON a.id=l.agent_id JOIN hagency_agent_v1.devices d ON d.id=l.device_id JOIN hagency_agent_v1.sessions s ON s.id=d.session_id WHERE l.agent_id=o.agent_id AND l.epoch=o.delivery_epoch AND a.execution_device_id=l.device_id AND l.device_generation=d.generation AND d.user_id=o.owner_user_id AND s.user_id=o.owner_user_id AND NOT d.revoked AND NOT s.revoked AND s.valid_until_ms>$1 AND l.expires_at_ms>$1))", now).await?;
        Ok(events)
    }

    /// Discover candidates without taking the cross-domain writer lock. Under the lock
    /// revalidate the same predicate on at most 64 indexed primary keys. Allow
    /// short writers on the same worker tick to finish before deferring the batch.
    async fn clean_dispatch_batch(
        &self,
        table: &'static str,
        update: &'static str,
        predicate: &'static str,
        cutoff: i64,
    ) -> Result<usize> {
        #[derive(diesel::QueryableByName)]
        struct Id {
            #[diesel(sql_type=Text)]
            id: String,
        }
        let alias = if table == "owner_events e" { "e" } else { "o" };
        // All SQL fragments are private constants from invalidate_stale_dispatches.
        let select = format!(
            "SELECT {alias}.id FROM hagency_agent_v1.{table} WHERE ({predicate}) ORDER BY {alias}.id LIMIT 64"
        );
        let ids = self
            .db
            .with_connection(async |db| {
                sql_query(select)
                    .bind::<BigInt, _>(cutoff)
                    .load::<Id>(db)
                    .await
            })
            .await?;
        if ids.is_empty() {
            return Ok(0);
        }
        let ids: Vec<_> = ids.into_iter().map(|row| row.id).collect();
        let sql = format!(
            "UPDATE hagency_agent_v1.{table} SET {update} WHERE {alias}.id=ANY($2) AND ({predicate})"
        );
        let result = self
            .db
            .write_transaction_with_wait(std::time::Duration::from_millis(250), async |db| {
                Ok(sql_query(sql)
                    .bind::<BigInt, _>(cutoff)
                    .bind::<diesel::sql_types::Array<Text>, _>(&ids)
                    .execute(db)
                    .await?)
            })
            .await;
        match result {
            Ok(count) if count > 0 => {
                self.wakeups.request_notices.notify_one();
                Ok(count)
            }
            Err(Error::Unavailable("domain_writer_busy")) => Ok(0),
            outcome => outcome,
        }
    }
    /// Trusted sender worker only: retrieve metadata then fetch live gateway facts.
    /// Do not expose this endpoint to user/device credentials.
    pub async fn reply_candidates(&self, limit: usize, now: i64) -> Result<Vec<ReplyIntent>> {
        self.reply_candidates_after("", limit, now).await
    }
    /// Trusted worker circular scan. The cursor advances even on Matrix failure;
    /// original intents, payloads and transaction identifiers never change.
    pub(crate) async fn reply_candidates_after(
        &self,
        cursor: &str,
        limit: usize,
        now: i64,
    ) -> Result<Vec<ReplyIntent>> {
        if limit == 0 || limit > self.limits.max_batch {
            return Err(Error::Invalid("invalid_batch_limit"));
        }
        self.db.with_connection(async |db| {

        Ok(sql_query("SELECT id,owner_event_id,agent_id,binding_id,owner_user_id,room_id,puppet_mxid,thread_root,body,payload_digest,matrix_txn_id,binding_generation,dispatch_epoch,delivery_epoch,state,delivery_blocked,worker_token,worker_until_ms,matrix_event_id,(SELECT requester_mxid FROM hagency_agent_v1.owner_events WHERE id=owner_event_id) AS requester_mxid FROM hagency_agent_v1.reply_outbox o WHERE state IN ('pending','unknown','sending') AND NOT delivery_blocked AND EXISTS(SELECT 1 FROM hagency_agent_v1.bindings b JOIN hagency_agent_v1.agents a ON a.id=b.agent_id JOIN hagency_agent_v1.users u ON u.id=a.owner_user_id LEFT JOIN hagency_agent_v1.projects p ON p.id=b.project_id LEFT JOIN hagency_agent_v1.rooms r ON r.room_id=b.room_id AND r.project_id=b.project_id JOIN hagency_agent_v1.execution_leases l ON l.agent_id=a.id JOIN hagency_agent_v1.devices d ON d.id=l.device_id JOIN hagency_agent_v1.sessions s ON s.id=d.session_id WHERE b.id=o.binding_id AND b.generation=o.binding_generation AND b.state='active' AND a.state='active' AND u.active AND ((b.scope_kind='project' AND a.visibility='public' AND p.active AND r.active) OR (b.scope_kind='owner_direct' AND a.owner_direct_room_id=b.room_id)) AND NOT b.admin_project_paused AND NOT b.admin_room_paused AND l.epoch=o.delivery_epoch AND a.execution_device_id=l.device_id AND l.device_generation=d.generation AND NOT d.revoked AND NOT s.revoked AND d.user_id=o.owner_user_id AND s.user_id=o.owner_user_id AND l.expires_at_ms>greatest($1,(extract(epoch from clock_timestamp())*1000)::bigint) AND s.valid_until_ms>greatest($1,(extract(epoch from clock_timestamp())*1000)::bigint)) AND worker_until_ms<=greatest($1,(extract(epoch from clock_timestamp())*1000)::bigint) ORDER BY (id<=$3),id LIMIT $2")
            .bind::<BigInt,_>(now).bind::<BigInt,_>(limit as i64).bind::<Text,_>(cursor).load(&mut *db).await?)
    }).await
    }
    /// Trusted routing worker scan over the existing durable AS inbox. No body
    /// is exposed through a public DTO, and no retry is acknowledged as routed.
    pub(crate) async fn routing_candidates_after(
        &self,
        cursor: &str,
        limit: usize,
    ) -> Result<Vec<crate::appservice::PendingTransaction>> {
        if limit == 0 || limit > 100 {
            return Err(Error::Invalid("invalid_batch_limit"));
        }
        self.db.with_connection(async |db| {

        // Bound both halves of the circular cursor before joining payloads.
        // Sorting every pending row by a cursor-dependent boolean prevents an
        // index from satisfying the order as the queue grows.
        Ok(sql_query("WITH candidates AS ((SELECT transaction_id,0 AS wrap FROM hagency_agent_v1.routing_jobs WHERE state='pending' AND transaction_id>$1 ORDER BY transaction_id LIMIT $2) UNION ALL (SELECT transaction_id,1 AS wrap FROM hagency_agent_v1.routing_jobs WHERE state='pending' AND transaction_id<=$1 ORDER BY transaction_id LIMIT $2)) SELECT t.id,t.body,t.received_at_ms FROM candidates c JOIN hagency_agent_v1.inbound_transactions t ON t.id=c.transaction_id ORDER BY c.wrap,c.transaction_id LIMIT $2").bind::<Text,_>(cursor).bind::<BigInt,_>(limit as i64).load(&mut *db).await?)
    }).await
    }
    /// Durable send intent before network I/O. Retrying unknown/sending uses the
    /// original sender, room, payload and Matrix transaction ID unchanged.
    pub async fn claim_reply(&self, id: &str, f: &DeliveryFacts, now: i64) -> Result<ReplyIntent> {
        self.claim_reply_guarded(id, f, now, None).await
    }
    pub(crate) async fn claim_reply_guarded(
        &self,
        id: &str,
        f: &DeliveryFacts,
        now: i64,
        gate: Option<&crate::worker_runtime::ClaimGate>,
    ) -> Result<ReplyIntent> {
        let candidate = {
            self.db
                .with_connection(async |db| Self::reply(&mut *db, id).await)
                .await?
        };
        self.observe_delivery_authority(
            None,
            &candidate.binding_id,
            &candidate.requester_mxid,
            Some(&candidate.owner_event_id),
            f,
            now,
        )
        .await?;
        self.db.write_transaction(async |db:&mut AsyncPgConnection| {

            {
                use crate::schema::agent_tables::reply_outbox as q;
                let params = (id,);
                q::table
                    .select((true.into_sql::<diesel::sql_types::Bool>(),))
                    .filter((q::id).eq(&params.0))
                    .for_update()
                    .get_result::<Flag>(db)
                    .await
            }?;
            let now=Self::clock(db,now).await?;let intent=Self::reply(db,id).await?;
            if intent.delivery_blocked||intent.state=="sent"||intent.state=="cancelled" {return Err(Error::Conflict("reply_not_sendable"));}
            if intent.worker_until_ms>now {return Err(Error::Conflict("reply_sender_busy"));}
            let scope=Self::scope(db,&intent.binding_id).await?;
            let requester={
                use crate::schema::agent_tables::owner_events as q;
                let params = (&intent.owner_event_id,);
                q::table
                    .select((q::requester_mxid, q::digest))
                    .filter((q::id).eq(&params.0))
                    .get_result::<Existing>(db)
                    .await
            }?;
            facts(&scope,&requester.id,f,now)?;
            if scope.binding_generation!=intent.binding_generation||scope.owner_user_id!=intent.owner_user_id||scope.agent_id!=intent.agent_id||scope.puppet_mxid!=intent.puppet_mxid {return Err(Error::Unauthorized("reply_scope_revoked"));}
            // Revalidate the underlying device/session when actually sending.
            let lease=sql_query("SELECT true AS matched FROM hagency_agent_v1.execution_leases l JOIN hagency_agent_v1.devices d ON d.id=l.device_id JOIN hagency_agent_v1.sessions s ON s.id=d.session_id JOIN hagency_agent_v1.users u ON u.id=d.user_id JOIN hagency_agent_v1.agents a ON a.id=l.agent_id AND a.execution_device_id=l.device_id WHERE l.agent_id=$1 AND l.owner_user_id=$2 AND l.epoch=$3 AND l.device_generation=d.generation AND NOT d.revoked AND NOT s.revoked AND s.user_id=l.owner_user_id AND d.user_id=l.owner_user_id AND u.active AND s.valid_until_ms>greatest($4,(extract(epoch from clock_timestamp())*1000)::bigint) AND l.expires_at_ms>greatest($4,(extract(epoch from clock_timestamp())*1000)::bigint) FOR SHARE OF d,s,u")
                .bind::<Text,_>(&intent.agent_id).bind::<Text,_>(&intent.owner_user_id).bind::<BigInt,_>(intent.delivery_epoch).bind::<BigInt,_>(now).get_result::<Flag>(db).await;
            match lease {Ok(_)=>(),Err(diesel::result::Error::NotFound)=>return Err(Error::Unauthorized("reply_lease_expired")),Err(e)=>return Err(e.into())}
            let deadline=sql_query("SELECT (l.expires_at_ms>greatest($2,(extract(epoch from clock_timestamp())*1000)::bigint) AND s.valid_until_ms>greatest($2,(extract(epoch from clock_timestamp())*1000)::bigint)) AS matched FROM hagency_agent_v1.execution_leases l JOIN hagency_agent_v1.devices d ON d.id=l.device_id JOIN hagency_agent_v1.sessions s ON s.id=d.session_id WHERE l.agent_id=$1").bind::<Text,_>(&intent.agent_id).bind::<BigInt,_>(now).get_result::<Flag>(db).await?;
            if !deadline.matched {return Err(Error::Unauthorized("reply_lease_expired"));}
            facts(&scope,&requester.id,f,Self::clock(db,now).await?)?;
            let _admission=gate.map(crate::worker_runtime::ClaimGate::admit).transpose()?;
            let worker=secret_token();
            {
                use crate::schema::agent_tables::reply_outbox as q;
                let params = (worker, now + self.limits.worker_lease_ms, id);
                diesel::update(q::table)
                    .filter((q::id).eq(&params.2))
                    .set((
                        q::state.eq("sending"),
                        q::worker_token.eq(&params.0),
                        q::worker_until_ms.eq(&params.1),
                    ))
                    .execute(db)
                    .await
            }?;Self::reply(db,id).await
        }).await
    }
    /// Trusted recovery worker only. Recording verified historical network effect
    /// is permitted after revocation; this performs no send, never unblocks delivery,
    /// and never starts a new model execution.
    pub async fn reconcile_reply_sent(
        &self,
        id: &str,
        observed: &ObservedReply,
        now: i64,
    ) -> Result<ReplyIntent> {
        matrix_id(&observed.event_id, '$')?;
        self.db
            .write_transaction(async |db: &mut AsyncPgConnection| {
                let now = Self::clock(db, now).await?;
                let intent = Self::reply(db, id).await?;
                if observed.observed_at_ms < 0
                    || observed.observed_at_ms > now
                    || now - observed.observed_at_ms > 30_000
                {
                    return Err(Error::Unavailable("matrix_state_unavailable"));
                }
                if intent.matrix_txn_id != observed.matrix_txn_id
                    || intent.puppet_mxid != observed.sender_mxid
                    || intent.room_id != observed.room_id
                    || intent.thread_root != observed.thread_root
                    || intent.body != observed.body
                {
                    return Err(Error::Conflict("matrix_reply_observation_mismatch"));
                }
                if intent.state == "sent" {
                    if intent.matrix_event_id.as_deref() != Some(&observed.event_id) {
                        return Err(Error::Conflict("matrix_reply_identity_changed"));
                    }
                    return Ok(intent);
                }
                if !matches!(intent.state.as_str(), "unknown" | "sending") {
                    return Err(Error::Conflict("reply_has_no_uncertain_send"));
                }
                {
                    use crate::schema::agent_tables::reply_outbox as q;
                    let params = (&observed.event_id, now, id);
                    diesel::update(q::table)
                        .filter((q::id).eq(&params.2))
                        .set((
                            q::state.eq("sent"),
                            q::matrix_event_id.eq(&params.0),
                            q::worker_until_ms.eq(&params.1),
                        ))
                        .execute(db)
                        .await
                }?;
                {
                    use crate::schema::agent_tables::domain_audit as q;
                    let params = (&intent.owner_user_id, id, now);
                    diesel::insert_into(q::table)
                        .values((
                            q::actor_user_id.eq(&params.0),
                            q::operation.eq("worker.reply.reconciled"),
                            q::object_id.eq(&params.1),
                            q::at_ms.eq(&params.2),
                        ))
                        .execute(db)
                        .await
                }?;
                Self::reply(db, id).await
            })
            .await
    }
    /// Exact sender observed a permanent Matrix refusal (403 or M_TOO_LARGE).
    /// Keep possible earlier network effects unknown, but prohibit every resend.
    pub(crate) async fn confirm_reply_permission_denied(
        &self,
        id: &str,
        worker: &str,
        now: i64,
    ) -> Result<ReplyIntent> {
        self.db
            .write_transaction(async |db: &mut AsyncPgConnection| {
                let current = Self::clock(db, now).await?;
                let intent = Self::reply(db, id).await?;
                if intent.worker_token.as_deref() != Some(worker) {
                    return Err(Error::Conflict("stale_reply_worker"));
                }
                if intent.state == "unknown" && intent.delivery_blocked {
                    return Ok(intent);
                }
                if intent.state != "sending" {
                    return Err(Error::Conflict("reply_not_sending"));
                }
                {
                    use crate::schema::agent_tables::reply_outbox as q;
                    let params = (current, id);
                    diesel::update(q::table)
                        .filter((q::id).eq(&params.1))
                        .set((
                            q::state.eq("unknown"),
                            q::delivery_blocked.eq(true),
                            q::worker_until_ms.eq(&params.0),
                        ))
                        .execute(db)
                        .await
                }?;
                Self::reply(db, id).await
            })
            .await
    }
    /// Record actual send outcome even if authority was revoked while HTTP was in
    /// flight. Revocation cannot physically undo an already issued Matrix send.
    pub async fn confirm_reply(
        &self,
        id: &str,
        worker_token: &str,
        event_id: Option<&str>,
        now: i64,
    ) -> Result<ReplyIntent> {
        if let Some(event) = event_id {
            matrix_id(event, '$')?;
        }
        self.db
            .write_transaction(async |db: &mut AsyncPgConnection| {
                let intent = Self::reply(db, id).await?;
                if intent.worker_token.as_deref() != Some(worker_token) {
                    return Err(Error::Conflict("stale_reply_worker"));
                }
                if intent.state == "sent" {
                    if intent.matrix_event_id.as_deref() != event_id {
                        return Err(Error::Conflict("matrix_reply_identity_changed"));
                    }
                    return Ok(intent);
                }
                if intent.state != "sending" {
                    return Err(Error::Conflict("reply_not_sending"));
                }
                {
                    use crate::schema::agent_tables::reply_outbox as q;
                    let params = (
                        if event_id.is_some() {
                            "sent"
                        } else {
                            "unknown"
                        },
                        event_id,
                        Self::clock(db, now).await?,
                        id,
                    );
                    diesel::update(q::table)
                        .filter((q::id).eq(&params.3))
                        .set((
                            q::state.eq(&params.0),
                            q::matrix_event_id.eq(&params.1),
                            q::worker_until_ms.eq(&params.2),
                        ))
                        .execute(db)
                        .await
                }?;
                Self::reply(db, id).await
            })
            .await
    }
}
fn device(p: &Principal) -> Result<(&str, i64)> {
    match (&p.device_id, p.device_generation) {
        (Some(id), Some(generation)) if generation > 0 => Ok((id, generation)),
        _ => Err(Error::Unauthorized("device_authorization_required")),
    }
}
fn unauthorized(error: diesel::result::Error) -> Error {
    if error == diesel::result::Error::NotFound {
        Error::Unauthorized("transport_scope_not_authorized")
    } else {
        error.into()
    }
}
fn matrix_id(value: &str, sigil: char) -> Result<()> {
    if value.len() > 512
        || !value.starts_with(sigil)
        || value.len() < 2
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        Err(Error::Invalid("invalid_matrix_identifier"))
    } else {
        Ok(())
    }
}
fn message(body: &str, max: usize) -> Result<()> {
    if body.trim().is_empty() || body.len() > max || body.contains('\0') {
        Err(Error::Invalid("invalid_message_body"))
    } else {
        Ok(())
    }
}
fn observation(scope: &RoutingScope, requester: &str, f: &DeliveryFacts, now: i64) -> Result<()> {
    let now = now.max(crate::api::now_ms());
    if f.observed_at_ms < 0 || f.observed_at_ms > now || now - f.observed_at_ms > 30_000 {
        return Err(Error::Unavailable("matrix_state_unavailable"));
    }
    if scope.owner_mxid != f.owner_mxid
        || scope.puppet_mxid != f.puppet_mxid
        || scope.room_id != f.room_id
        || scope.space_id != f.space_id
        || requester != f.requester_mxid
    {
        return Err(Error::Unauthorized("matrix_observation_scope_mismatch"));
    }
    Ok(())
}
fn facts(scope: &RoutingScope, requester: &str, f: &DeliveryFacts, now: i64) -> Result<()> {
    delivery_facts(scope, requester, f, now, false, false)
}
/// The executor holds the Agent's Matrix device, so the Room's own encryption
/// state is accepted; whoever addressed the Agent there may be the requester.
fn facts_in_room(scope: &RoutingScope, requester: &str, f: &DeliveryFacts, now: i64) -> Result<()> {
    delivery_facts(scope, requester, f, now, f.encrypted, false)
}
fn delivery_facts(
    scope: &RoutingScope,
    requester: &str,
    f: &DeliveryFacts,
    now: i64,
    encrypted: bool,
    owner_only: bool,
) -> Result<()> {
    let now = now.max(crate::api::now_ms());
    if f.observed_at_ms < 0 || f.observed_at_ms > now || now - f.observed_at_ms > 30_000 {
        return Err(Error::Unavailable("matrix_state_unavailable"));
    }
    if !scope.active
        || scope.owner_mxid != f.owner_mxid
        || scope.puppet_mxid != f.puppet_mxid
        || scope.room_id != f.room_id
        || scope.space_id != f.space_id
        || requester != f.requester_mxid
        || !f.owner_in_room
        || (if scope.space_id.is_empty() {
            !f.owner_direct_valid || (owner_only && requester != scope.owner_mxid)
        } else {
            !f.owner_in_space || !f.room_in_space
        })
        || !f.requester_in_room
        || !f.puppet_in_room
        || !f.puppet_can_send_message
    {
        return Err(Error::Unauthorized("room_delivery_denied"));
    }
    if f.encrypted != encrypted {
        return Err(Error::Conflict("encrypted_room_requires_client_crypto"));
    }
    Ok(())
}
/// Facts for anything the server itself sends: replies, status notices and
/// reactions are plaintext, so they never go into an encrypted Room.
fn plaintext_sendable(
    scope: &RoutingScope,
    requester: &str,
    f: &DeliveryFacts,
    now: i64,
) -> Result<()> {
    facts(scope, requester, f, now)?;
    if f.encrypted {
        return Err(Error::Conflict("encrypted_room_requires_client_crypto"));
    }
    Ok(())
}
fn fenced(event: &Dispatch, p: &Principal, lease: &LeaseRef) -> Result<()> {
    if event.agent_id != lease.agent_id
        || event.dispatch_epoch != Some(lease.epoch)
        || event.dispatch_device_id.as_deref() != Some(device(p)?.0)
    {
        Err(Error::Unauthorized("dispatch_epoch_expired"))
    } else {
        Ok(())
    }
}
#[cfg(test)]
#[path = "transport_tests.rs"]
mod tests;
#[cfg(test)]
pub(crate) use tests::issuance_tests::LoginServer;
