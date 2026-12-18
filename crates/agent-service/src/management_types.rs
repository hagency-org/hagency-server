//! Versioned shared-resource management wire types. Authority is host supplied.
use crate::{Error, Result, key};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub const PROTOCOL: &str = "hagency-management-v1";
pub(crate) const SHARED_AGENT_E2EE: &str = "shared-agent-e2ee-v1";
pub const MAX_BYTES: usize = 16 * 1024;
pub const MAX_PAGE: i64 = 32;

pub struct PasionAdministrator {
    pub subject: String,
    pub mxid: String,
}

type AdministratorLookup = dyn Fn() -> Pin<Box<dyn Future<Output = Result<Vec<PasionAdministrator>>> + Send>>
    + Send
    + Sync;

#[derive(Clone)]
enum Administrator {
    Designated(String),
    Pasion {
        lookup: Arc<AdministratorLookup>,
        members: Arc<[PasionAdministrator]>,
    },
}

/// Constructed by the server configuration loader, never from an API body.
#[derive(Clone)]
pub struct ManagementPolicy {
    administrator: Administrator,
    project_reservations: bool,
    parent_settlement: bool,
    project_setup: bool,
    agent_admission: bool,
    agent_executor: bool,
    agent_matrix_provisioning: bool,
    agent_runtime_provisioning: bool,
    shared_execution: bool,
    require_isolated_executor: bool,
    shared_successors: bool,
    shared_durable_intake: bool,
    shared_demands: bool,
    shared_thread_context: bool,
    agent_budget_deltas: bool,
    shared_budget_execution: bool,
    pool_grant_succession: bool,
    shared_demand_reoffers: bool,
}
impl ManagementPolicy {
    pub fn new(administrator: String, server: &str) -> Result<Self> {
        local_user(&administrator, server)?;
        Ok(Self::for_administrator(Administrator::Designated(
            administrator,
        )))
    }
    pub fn pasion(lookup: Arc<AdministratorLookup>) -> Self {
        Self::for_administrator(Administrator::Pasion {
            lookup,
            members: Arc::from([]),
        })
    }
    fn for_administrator(administrator: Administrator) -> Self {
        Self {
            administrator,
            project_reservations: false,
            parent_settlement: false,
            project_setup: false,
            agent_admission: false,
            agent_executor: false,
            agent_matrix_provisioning: false,
            agent_runtime_provisioning: false,
            shared_execution: false,
            require_isolated_executor: false,
            shared_successors: false,
            shared_durable_intake: false,
            shared_demands: false,
            shared_thread_context: false,
            agent_budget_deltas: false,
            shared_budget_execution: false,
            pool_grant_succession: false,
            shared_demand_reoffers: false,
        }
    }
    /// Renewal and amendment of pool grants, and Agent lifetime following the
    /// pool's capacity chain. Off: chains stay one grant long, as before.
    pub fn with_pool_grant_succession(mut self, enabled: bool) -> Self {
        self.pool_grant_succession = enabled;
        self
    }
    pub fn pool_grant_succession(&self) -> bool {
        self.pool_grant_succession
    }
    pub fn with_shared_budget_execution(mut self, enabled: bool) -> Self {
        self.shared_budget_execution = enabled;
        self
    }
    pub fn shared_budget_execution(&self) -> bool {
        self.shared_budget_execution
    }
    pub fn with_agent_budget_deltas(mut self, enabled: bool) -> Self {
        self.agent_budget_deltas = enabled;
        self
    }
    pub fn agent_budget_deltas(&self) -> bool {
        self.agent_budget_deltas
    }
    pub fn with_shared_thread_context(mut self, enabled: bool) -> Self {
        self.shared_thread_context = enabled;
        self
    }
    pub fn shared_thread_context(&self) -> bool {
        self.shared_thread_context
    }
    pub fn with_shared_demands(mut self, enabled: bool) -> Self {
        self.shared_demands = enabled;
        self
    }
    pub fn shared_demands(&self) -> bool {
        self.shared_demands
    }
    pub fn with_shared_durable_intake(mut self, enabled: bool) -> Self {
        self.shared_durable_intake = enabled;
        self
    }
    pub fn shared_durable_intake(&self) -> bool {
        self.shared_durable_intake
    }
    pub fn with_shared_successors(mut self, enabled: bool) -> Self {
        self.shared_successors = enabled;
        self
    }
    pub fn shared_successors(&self) -> bool {
        self.shared_successors
    }
    pub fn with_shared_execution(mut self, enabled: bool) -> Self {
        self.shared_execution = enabled;
        self
    }
    pub fn shared_execution(&self) -> bool {
        self.shared_execution
    }
    /// Shared-execution admission only for executors with a current administrator isolation attestation (Kata/Firecracker).
    pub fn with_require_isolated_executor(mut self, enabled: bool) -> Self {
        self.require_isolated_executor = enabled;
        self
    }
    pub fn require_isolated_executor(&self) -> bool {
        self.require_isolated_executor
    }
    pub fn with_agent_runtime_provisioning(mut self, enabled: bool) -> Self {
        self.agent_runtime_provisioning = enabled;
        self
    }
    pub fn agent_runtime_provisioning(&self) -> bool {
        self.agent_runtime_provisioning
    }
    pub fn with_agent_executor(mut self, enabled: bool) -> Self {
        self.agent_executor = enabled;
        self
    }
    pub fn with_agent_matrix_provisioning(mut self, enabled: bool) -> Self {
        self.agent_matrix_provisioning = enabled;
        self
    }
    pub fn agent_matrix_provisioning(&self) -> bool {
        self.agent_matrix_provisioning
    }
    pub fn agent_executor(&self) -> bool {
        self.agent_executor
    }
    pub(crate) async fn resolve(&self) -> Result<Cow<'_, Self>> {
        let Administrator::Pasion { lookup, .. } = &self.administrator else {
            return Ok(Cow::Borrowed(self));
        };
        let mut policy = self.clone();
        policy.administrator = Administrator::Pasion {
            lookup: lookup.clone(),
            members: lookup().await?.into(),
        };
        Ok(Cow::Owned(policy))
    }
    pub(crate) fn can_administer(&self, principal: &crate::store::Principal) -> bool {
        match &self.administrator {
            Administrator::Designated(mxid) => mxid == &principal.mxid,
            Administrator::Pasion { members, .. } => members.iter().any(|administrator| {
                administrator.subject == principal.subject && administrator.mxid == principal.mxid
            }),
        }
    }
    pub(crate) fn can_review(&self, principal: &crate::store::Principal, assignee: &str) -> bool {
        self.can_administer(principal)
            && (self.uses_pasion_administrators()
                || assignee.is_empty()
                || assignee == principal.mxid)
    }
    pub(crate) fn uses_pasion_administrators(&self) -> bool {
        matches!(self.administrator, Administrator::Pasion { .. })
    }
    pub(crate) fn assigned_administrator(&self) -> &str {
        // An empty assignee denotes the shared administrator queue. Matrix IDs
        // are always nonempty. The v1 wire field remains a string.
        match &self.administrator {
            Administrator::Designated(mxid) => mxid,
            Administrator::Pasion { .. } => "",
        }
    }
    pub(crate) fn session_administrator<'a>(
        &'a self,
        principal: &'a crate::store::Principal,
    ) -> &'a str {
        if self.can_administer(principal) {
            &principal.mxid
        } else {
            self.assigned_administrator()
        }
    }
    pub(crate) fn administrator_recipients(&self) -> impl Iterator<Item = String> + '_ {
        let (designated, members) = match &self.administrator {
            Administrator::Designated(mxid) => (Some(mxid), &[][..]),
            Administrator::Pasion { members, .. } => (None, members.as_ref()),
        };
        designated
            .into_iter()
            .cloned()
            .chain(members.iter().map(|member| member.mxid.clone()))
    }
    pub fn with_agent_admission(mut self, enabled: bool) -> Self {
        self.agent_admission = enabled;
        self
    }
    pub fn agent_admission(&self) -> bool {
        self.agent_admission
    }
    pub fn with_project_reservations(mut self, enabled: bool) -> Self {
        self.project_reservations = enabled;
        self
    }
    /// Time-limit rule 3: a message whose process ended before its turn
    /// began is taken back and offered again, for an executor that says it
    /// takes messages back (`shared-demand-retry-v2`). Its own switch, and
    /// only with demand retries, which keep working when it is off.
    pub fn with_shared_demand_reoffers(mut self, enabled: bool) -> Self {
        self.shared_demand_reoffers = enabled;
        self
    }
    /// The switch and every gate of demand retries: discovery, the retry
    /// route, the poll and the database's release all follow this one
    /// predicate.
    pub fn shared_demand_reoffers(&self) -> bool {
        self.shared_demand_reoffers && self.shared_demand_retries()
    }
    /// Every gate of the shared demand retry route (ADR-193 amendment): the
    /// route and the advertised capability use this one predicate.
    pub fn shared_demand_retries(&self) -> bool {
        self.shared_automatic_delivery()
    }
    pub(crate) fn shared_issuance(&self) -> bool {
        self.shared_execution()
            && self.agent_matrix_provisioning()
            && self.agent_executor()
            && self.agent_admission()
            && self.project_reservations()
    }
    pub(crate) fn shared_automatic_delivery(&self) -> bool {
        self.shared_issuance()
            && self.shared_successors()
            && self.shared_durable_intake()
            && self.shared_demands()
    }
    pub fn project_reservations(&self) -> bool {
        self.project_reservations
    }
    pub fn with_parent_settlement(mut self, enabled: bool) -> Self {
        self.parent_settlement = enabled;
        self
    }
    pub fn with_project_setup(mut self, enabled: bool) -> Self {
        self.project_setup = enabled;
        self
    }
    pub fn project_setup(&self) -> bool {
        self.project_setup
    }
    pub fn parent_settlement(&self) -> bool {
        self.parent_settlement
    }
}
pub(crate) fn local_user(value: &str, server: &str) -> Result<()> {
    if value.len() > 255
        || !value.starts_with('@')
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
        || !value[1..]
            .split_once(':')
            .is_some_and(|(local, host)| !local.is_empty() && host == server)
    {
        return Err(Error::Invalid("invalid_management_user"));
    }
    Ok(())
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Runtime {
    Codex,
    Claude,
    Octos,
    Antigravity,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContributionInput {
    /// Owner confirms capacity before this offer enters the administrator inbox.
    /// Omitted on legacy commands so their replay digest remains unchanged.
    #[serde(default, skip_serializing_if = "is_false")]
    pub publication_first: bool,
    pub command_id: String,
    pub resource_id: String,
    pub resource_revision: String,
    pub label: String,
    pub runtime: Runtime,
    pub capabilities: BTreeSet<String>,
    pub coordinator_mxid: String,
    /// The provider account the resource runs on, as a digest the Desktop
    /// makes for this owner. The pools of one account are offered from one
    /// device. Absent when the Desktop sends none, and for a runtime whose
    /// account reads differently on each computer (Octos). It is not part of
    /// the command's replay digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_key: Option<String>,
}
fn is_false(value: &bool) -> bool {
    !*value
}
impl ContributionInput {
    pub(crate) fn validate(&self, server: &str) -> Result<()> {
        key(&self.command_id)?;
        key(&self.resource_id)?;
        if self.account_key.as_ref().is_some_and(|account| {
            account.len() != 64
                || !account
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }) {
            return Err(Error::Invalid("invalid_resource_account"));
        }
        if self.resource_revision.len() != 64
            || !self
                .resource_revision
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || self.label.trim().is_empty()
            || self.label.len() > 160
            || self.label.chars().any(char::is_control)
            || self.capabilities.is_empty()
            || self.capabilities.len() > 16
        {
            return Err(Error::Invalid("invalid_resource_offer"));
        }
        for value in &self.capabilities {
            if value.is_empty()
                || value.len() > 80
                || !value
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-/".contains(&b))
            {
                return Err(Error::Invalid("invalid_resource_capability"));
            }
        }
        local_user(&self.coordinator_mxid, server)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Approve,
    Reject,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DecisionInput {
    pub command_id: String,
    pub expected_revision: i64,
    pub decision: Decision,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RevokeInput {
    pub command_id: String,
    pub expected_revision: i64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecoverCommandInput {
    pub operation: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VerifyConnectionInput {
    pub command_id: String,
    pub expected_revision: i64,
    pub resource_id: String,
    pub resource_revision: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionVerification {
    pub status: String,
    pub verified_at_ms: i64,
    pub fresh_until_ms: i64,
}
#[derive(Default, Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ManagementQuery {
    pub after: Option<String>,
    #[serde(default)]
    pub needs_my_action: bool,
    /// Older clients understand only resource admissions.
    #[serde(default)]
    pub include_projects: bool,
    #[serde(default)]
    pub include_allocations: bool,
}
impl ManagementQuery {
    pub(crate) fn validate(&self) -> Result<()> {
        if let Some(after) = &self.after {
            key(after)?;
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Contribution {
    #[serde(default, skip_serializing_if = "is_false")]
    pub publication_first: bool,
    pub id: String,
    pub owner_mxid: String,
    pub executor_device_id: String,
    pub executor_generation: i64,
    pub resource_id: String,
    pub resource_revision: String,
    pub label: String,
    pub runtime: Runtime,
    pub capabilities: BTreeSet<String>,
    pub coordinator_mxid: String,
    pub state: String,
    pub revision: i64,
    pub request_id: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    #[serde(default)]
    pub verification: Option<ConnectionVerification>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagementRequest {
    pub id: String,
    pub kind: String,
    pub contribution_id: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub allocation_id: Option<String>,
    #[serde(default)]
    pub project_name: Option<String>,
    #[serde(default)]
    pub resource_label: Option<String>,
    pub requester_mxid: String,
    /// Empty for requests submitted to the shared Pasion administrator inbox.
    pub approver_mxid: String,
    pub state: String,
    pub revision: i64,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
    pub decided_at_ms: Option<i64>,
    pub can_decide: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Admission {
    pub contribution: Contribution,
    pub request: ManagementRequest,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagementPage<T> {
    pub protocol: &'static str,
    pub observed_at_ms: i64,
    pub items: Vec<T>,
    pub next_after: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectRequestInput {
    pub command_id: String,
    pub contribution_id: String,
    pub name: String,
    pub purpose: String,
    /// Requested tokens per calendar month. This expresses intent, not an
    /// allocation or a billing period already started; the later executor
    /// allocation must establish its timezone, start, and renewal boundary.
    pub requested_tokens: i64,
}
impl ProjectRequestInput {
    pub(crate) fn validate(&self) -> Result<()> {
        key(&self.command_id)?;
        key(&self.contribution_id)?;
        if self.name.trim().is_empty()
            || self.name.len() > 160
            || self.name.chars().any(char::is_control)
            || self.purpose.trim().is_empty()
            || self.purpose.len() > 2000
            || self.purpose.chars().any(|c| c.is_control() && c != '\n')
            || !(1..=9_007_199_254_740_991).contains(&self.requested_tokens)
        {
            return Err(Error::Invalid("invalid_project_request"));
        }
        Ok(())
    }
}
/// Approval is a project plan. A separate executor-confirmed allocation and
/// Matrix setup are required before this can become an executable project.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectPlan {
    pub id: String,
    pub manager_mxid: String,
    pub contribution_id: String,
    pub resource_label: String,
    pub coordinator_mxid: String,
    pub name: String,
    pub purpose: String,
    /// Monthly token request, with the same semantics as ProjectRequestInput.
    pub requested_tokens: i64,
    pub state: String,
    pub revision: i64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub allocation_status: String,
    pub can_revoke: bool,
    pub request: ManagementRequest,
}
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CatalogQuery {
    pub after: Option<String>,
    pub capability: Option<String>,
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogResource {
    pub id: String,
    pub label: String,
    pub runtime: Runtime,
    pub capabilities: BTreeSet<String>,
    pub coordinator_mxid: String,
    pub verification: Option<ConnectionVerification>,
}
