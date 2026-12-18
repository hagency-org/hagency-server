//! Exact bounded management routes, authenticated with the existing device grant.
use salvo::http::Method;
use salvo::prelude::*;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::domain::DomainStore;
use crate::management_types::*;
use crate::store::Store;
use crate::{Error, Result};
mod agents;
mod budget;
mod budget_execution;
mod capacity;
mod core;
mod pools;
mod session;
mod settlement;
mod shared;

async fn body<T: DeserializeOwned>(req: &mut Request) -> Result<T> {
    body_with_limit(req, MAX_BYTES).await
}
async fn body_with_limit<T: DeserializeOwned>(req: &mut Request, max_bytes: usize) -> Result<T> {
    let bytes = req
        .payload_with_max_size(max_bytes)
        .await
        .map_err(|_| Error::Invalid("invalid_management_payload"))?;
    serde_json::from_slice(bytes).map_err(|_| Error::Invalid("invalid_management_payload"))
}
pub(crate) async fn call(
    req: &mut Request,
    store: &Store,
    (domain, gateway): &(DomainStore, crate::gateway::Gateway),
    policy: Option<&ManagementPolicy>,
    credential: &str,
    matrix: Option<&crate::matrix_client::MatrixClient>,
    shared_encryption: bool,
) -> Result<Option<Value>> {
    let path = req.uri().path().to_owned();
    let Some(suffix) = path.strip_prefix("/hagency/api/v1/management/") else {
        return Ok(None);
    };
    let policy = policy.ok_or(Error::Unavailable("management_not_configured"))?;
    if req.uri().query().is_some() {
        return Err(Error::Invalid("invalid_management_payload"));
    }
    let p = store
        .authenticate(credential, crate::api::now_ms(), true)
        .await?;
    let policy = policy.resolve().await?;
    let policy = policy.as_ref();
    let parts = suffix.split('/').collect::<Vec<_>>();
    // A disabled crypto poll or device grant must not refresh a worker's
    // readiness. In-flight sends and confirmations keep their own checks.
    if req.method() == Method::POST
        && matches!(
            parts.as_slice(),
            ["shared-execution", "crypto", "poll" | "device"]
        )
        && !shared_encryption
    {
        return Err(Error::Unavailable("shared_encryption_unavailable"));
    }
    if req.method() == Method::POST
        && let Some(required) = crate::domain::shared_protocol::worker_route(&parts)
    {
        let mut values = req
            .headers()
            .get_all(crate::domain::shared_protocol::HEADER)
            .iter();
        let current = values.next().is_some_and(|value| {
            value.as_bytes() == crate::domain::shared_protocol::CURRENT.as_bytes()
        }) && values.next().is_none();
        if current || required {
            let satisfied = domain
                .observe_worker_policy(&p, current, policy.require_isolated_executor())
                .await?;
            if required && !current {
                return Err(Error::Conflict("owner_daemon_update_required"));
            }
            if required && !satisfied {
                return Err(Error::Conflict("executor_isolation_required"));
            }
        }
    }
    // Separate protocol groups keep the debug poll stack bounded as routes grow.
    let mut result = if let Some(value) = Box::pin(session::call(
        req,
        domain,
        policy,
        &p,
        shared_encryption,
        &parts,
    ))
    .await?
    {
        value
    } else if let Some(value) =
        Box::pin(pools::call(req, domain, policy, &p, gateway, &parts)).await?
    {
        value
    } else if let Some(value) = Box::pin(shared::call(
        req, domain, policy, &p, gateway, &parts, matrix,
    ))
    .await?
    {
        value
    } else if let Some(value) = Box::pin(budget_execution::call(
        req, domain, policy, &p, gateway, &parts,
    ))
    .await?
    {
        value
    } else if let Some(value) = Box::pin(settlement::call(req, domain, &p, &parts)).await? {
        value
    } else if let Some(value) = Box::pin(budget::call(req, domain, policy, &p, &parts)).await? {
        value
    } else if let Some(value) =
        Box::pin(agents::call(req, domain, policy, &p, gateway, &parts)).await?
    {
        value
    } else if let Some(value) = Box::pin(capacity::call(
        req, domain, policy, &p, gateway, matrix, &parts,
    ))
    .await?
    {
        value
    } else if let Some(value) =
        Box::pin(core::call(req, domain, policy, &p, gateway, &parts)).await?
    {
        value
    } else {
        return Err(Error::NotFound("not_found"));
    };
    result["observedAtMs"] = json!(domain.management_observed_at_ms().await?);
    // Keep reauthentication as the final await, including after the clock read.
    // Do not return private projections after a concurrent session/device revoke.
    store
        .authenticate(credential, crate::api::now_ms(), true)
        .await?;
    Ok(Some(result))
}
