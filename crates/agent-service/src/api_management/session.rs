//! Bounded route group; authentication, query rejection and final session recheck stay in the parent.
use super::*;

pub(super) async fn call(
    req: &mut Request,
    domain: &DomainStore,
    policy: &ManagementPolicy,
    p: &crate::store::Principal,
    shared_encryption: bool,
    parts: &[&str],
) -> Result<Option<Value>> {
    Ok(Some(match (req.method(), parts) {
        (&Method::GET, ["session"]) => {
            let mut features = vec![
                "resource-owner-coordinator-v1",
                crate::management_agent_cleanup_types::AGENT_CLEANUP_FEATURE,
                crate::management_agent_settlement_types::AGENT_SETTLEMENT_FEATURE,
                // Read/recovery/Stop remain available when issuance is disabled.
                crate::management_shared_intake_types::SHARED_RUN_CONTROL_FEATURE,
            ];
            // A first owner grant must be discoverable before any capacity
            // exists. Allocation readiness remains a separate check below.
            if policy.project_reservations() {
                features.push(crate::management_allocation_types::ADMISSION_BOUND_GRANTS_FEATURE);
                features.push(crate::management_allocation_types::POOL_MONTHLY_REGRANT_FEATURE);
                if policy.pool_grant_succession() {
                    features
                        .push(crate::management_allocation_types::POOL_GRANT_SUCCESSION_FEATURE);
                }
            }
            if domain.management_allocation_supported(p, policy).await? {
                features.push(crate::management_allocation_types::ALLOCATION_FEATURE);
                features.push(crate::management_allocation_types::ALLOCATION_REVIEW_FEATURE);
            }
            // Discovery describes the explicitly enabled protocol. Capacity
            // readiness independently gates effects; cleanup remains visible
            // when reservation issuance is disabled or no live hold remains.

            if policy.agent_admission() && policy.project_reservations() {
                features.push(crate::management_pool_types::POOL_AGENTS_FEATURE);
                if policy.pool_grant_succession() {
                    features.push("calendar-grants-v1");
                    features.push("pool-grant-limits-v1");
                    features.push("pool-publication-first-v1");
                    features.push("pool-renewal-policy-v1");
                }
                features.push(crate::management_agent_types::AGENT_ADMISSION_FEATURE);
            }
            if policy.shared_execution() {
                features.push(crate::management_shared_work_types::SHARED_WORK_HISTORY_FEATURE);
                features.push(crate::management_shared_work_types::POOL_WORK_HISTORY_FEATURE);
            }
            if policy.require_isolated_executor() {
                features.push("executor-isolation-required-v1");
            }
            // Older clients strictly decode assignment readiness. Publish the
            // host setting on the extensible management session instead.
            json!({
                "protocol": PROTOCOL,
                "account": p.mxid,
                "device": p.device_id,
                "deviceGeneration": p.device_generation,
                "administrator": policy.session_administrator(p),
                "canAdmitResources": policy.can_administer(p),
                "canApproveProjects": false,
                "encryptedDeliveryEnabled": shared_encryption,
                "features": features,
            })
        }
        _ => return Ok(None),
    }))
}
