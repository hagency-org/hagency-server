//! Assignment-scoped evidence intake. There is deliberately no demand consumer.
use diesel::sql_types::Array;

use super::*;
use crate::management_shared_intake_types::*;
use crate::transport::RoutedEvent;
const TTL: i64 = 86_400_000;
#[derive(QueryableByName)]
struct Control {
    #[diesel(sql_type=Text)]
    assignment_id: String,
    #[diesel(sql_type=BigInt)]
    revision: i64,
    #[diesel(sql_type=Text)]
    mode: String,
    #[diesel(sql_type=Nullable<BigInt>)]
    running_since_ms: Option<i64>,
    #[diesel(sql_type=BigInt)]
    updated_at_ms: i64,
    #[diesel(sql_type=Text)]
    origin: String,
}
impl Control {
    fn view(self) -> SharedRunControl {
        SharedRunControl {
            assignment_id: self.assignment_id,
            revision: self.revision,
            mode: self.mode,
            running_since_ms: self.running_since_ms,
            updated_at_ms: self.updated_at_ms,
            origin: self.origin,
        }
    }
}
#[derive(QueryableByName)]
struct Intake {
    #[diesel(sql_type=Text)]
    id: String,
    #[diesel(sql_type=Text)]
    event_id: String,
    #[diesel(sql_type=Text)]
    event_payload: String,
    #[diesel(sql_type=Text)]
    event_digest: String,
    #[diesel(sql_type=BigInt)]
    control_revision: i64,
    #[diesel(sql_type=BigInt)]
    received_at_ms: i64,
    #[diesel(sql_type=BigInt)]
    expires_at_ms: i64,
    #[diesel(sql_type=Text)]
    state: String,
    #[diesel(sql_type=Nullable<Text>)]
    reason: Option<String>,
}
/// What the candidate of an encrypted message recorded of the run control
/// it arrived under: the reason admission gave it, and its revision.
#[derive(QueryableByName)]
struct Arrival {
    #[diesel(sql_type=Nullable<Text>)]
    reason: Option<String>,
    #[diesel(sql_type=Nullable<BigInt>)]
    revision: Option<i64>,
}
impl Intake {
    fn view(self) -> SharedIntakeRecord {
        SharedIntakeRecord {
            id: self.id,
            event_id: self.event_id,
            control_revision: self.control_revision,
            state: self.state,
            reason: self.reason,
            received_at_ms: self.received_at_ms,
            expires_at_ms: self.expires_at_ms,
        }
    }
}
async fn control(db: &mut AsyncPgConnection, id: &str) -> Result<Control> {
    sql_query("SELECT * FROM hagency_agent_v1.management_shared_controls WHERE assignment_id=$1")
        .bind::<Text, _>(id)
        .get_result(db)
        .await
        .map_err(hidden)
}
pub(crate) async fn initialize(
    db: &mut AsyncPgConnection,
    id: &str,
    policy: &ManagementPolicy,
    now: i64,
) -> Result<()> {
    let armed = policy.shared_durable_intake();
    sql_query("INSERT INTO hagency_agent_v1.management_shared_controls(assignment_id,revision,mode,running_since_ms,updated_at_ms,origin) VALUES($1,1,$2,$3,$4,$5)").bind::<Text,_>(id).bind::<Text,_>(if armed {"running"}else{"manual"}).bind::<Nullable<BigInt>,_>(armed.then_some(now)).bind::<BigInt,_>(now).bind::<Text,_>(if armed {"approved_native_assignment"}else{"legacy_manual"}).execute(db).await?;
    Ok(())
}
pub(super) async fn paused(db: &mut AsyncPgConnection, id: &str) -> Result<bool> {
    Ok(sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_controls WHERE assignment_id=$1 AND mode='paused') AS matched").bind::<Text,_>(id).get_result::<Flag>(db).await?.matched)
}
pub(super) async fn running(db: &mut AsyncPgConnection, id: &str) -> Result<bool> {
    Ok(control(db, id).await?.mode == "running")
}
pub(super) async fn running_revision(db: &mut AsyncPgConnection, id: &str) -> Result<i64> {
    let current = control(db, id).await?;
    if current.mode != "running" {
        return Err(Error::Conflict("shared_assignment_not_running"));
    }
    Ok(current.revision)
}
pub(super) async fn assignment(db: &mut AsyncPgConnection, id: &str) -> Result<Work> {
    sql_query(format!("{WORK} JOIN hagency_agent_v1.management_shared_assignments a ON a.request_id=i.request_id WHERE a.id=$1 AND w.operation='agent.reserve'")).bind::<Text,_>(id).get_result(db).await.map_err(hidden)
}
/// Whether the reservation of assignment `id` stands at `now`: the check a new
/// message meets when it arrives and the polls make before they offer one
/// (`retainable`). A reservation that is gone or changed does not stand. With
/// `shared_agent_serves()` in the database it is the one rule of whether an
/// Agent can serve a new message, which the chat status reads and by which a
/// message is given back at its process's fence (`demands::release_terms`).
pub(super) async fn stands(
    db: &mut AsyncPgConnection,
    id: &str,
    server: &str,
    now: i64,
) -> Result<bool> {
    let stands = match assignment(db, id).await {
        Ok(w) => retainable(db, id, &w, server, now).await,
        Err(e) => Err(e),
    };
    match stands {
        Err(Error::Conflict(_) | Error::NotFound(_)) => Ok(false),
        stands => stands,
    }
}
pub(super) async fn member(db: &mut AsyncPgConnection, id: &str) -> Result<Membership> {
    sql_query("SELECT m.binding_id,m.binding_generation,m.room_id,m.space_id,m.puppet_mxid,u.mxid AS manager_mxid,q.pool_contribution_id IS NOT NULL AS pool_agent FROM hagency_agent_v1.shared_room_memberships m JOIN hagency_agent_v1.management_shared_assignments a ON a.id=m.assignment_id JOIN hagency_agent_v1.management_agent_requests q ON q.id=a.request_id JOIN hagency_agent_v1.users u ON u.id=a.manager_user_id WHERE a.id=$1 AND m.binding_id IS NULL AND m.state='matrix_verified'").bind::<Text,_>(id).get_result(db).await.optional()?.ok_or(Error::NotFound("shared_matrix_not_verified"))
}
pub(super) async fn member_for(
    db: &mut AsyncPgConnection,
    id: &str,
    room: &str,
) -> Result<Membership> {
    sql_query("SELECT m.binding_id,m.binding_generation,m.room_id,m.space_id,m.puppet_mxid,u.mxid AS manager_mxid,q.pool_contribution_id IS NOT NULL AS pool_agent FROM hagency_agent_v1.shared_room_memberships m JOIN hagency_agent_v1.management_shared_assignments a ON a.id=m.assignment_id JOIN hagency_agent_v1.management_agent_requests q ON q.id=a.request_id JOIN hagency_agent_v1.users u ON u.id=a.manager_user_id WHERE a.id=$1 AND m.room_id=$2 AND m.state='matrix_verified'").bind::<Text,_>(id).bind::<Text,_>(room).get_result(db).await.optional()?.ok_or(Error::NotFound("shared_matrix_not_verified"))
}
/// Whether each step of the processes of assignment `id` can validate its
/// reserve command (`w`) in full, as each does: the time zone database built
/// into this server may no longer read the calendar of its pool grant as it
/// was validated (its zone unknown, or the rules of its zone changed during
/// the grant's period, so that the period reads otherwise), and then each
/// step, a start included, is refused (`invalid_resource_grant_calendar`).
/// The demand poll then passes over the Agent, with a warning naming it, so
/// that it offers no message that could not be started; the message waits.
pub(super) fn steps_validate(id: &str, w: &Work, server: &str) -> Result<bool> {
    let c: ManagedAgentReserveCommand = decode(&w.payload)?;
    if c.validate(server).is_ok() {
        return Ok(true);
    }
    tracing::warn!(
        assignment_id = %id,
        "The calendar of an Agent's pool grant cannot be read: the demand poll passes over it"
    );
    Ok(false)
}
// Retention is not execution authorization. Deliberately ignore only transient
// executor-session expiry; revoked/replaced identity and all durable pins remain.
pub(super) async fn retainable(
    db: &mut AsyncPgConnection,
    id: &str,
    w: &Work,
    server: &str,
    now: i64,
) -> Result<bool> {
    let c: ManagedAgentReserveCommand = decode(&w.payload)?;
    // The command is kept as it was validated, and bound by its digest
    // (below), but for the calendar its pool grant carries: the time zone
    // database built into this server may no longer know its zone, or read
    // it otherwise. Whether the reservation stands is read without it, with
    // a warning naming the Agent, so that no read or intake of its rooms,
    // nor of another Agent, fails, and a message to it is still taken in
    // and waits. Each step of its own processes validates the command in
    // full, and is refused.
    c.validate_kept(server)?;
    if c.validate(server).is_err() {
        tracing::warn!(
            assignment_id = %id,
            "The calendar of an Agent's pool grant cannot be read: whether its reservation stands is read without it"
        );
    }
    if allocation_digest(&c)? != w.digest
        || c.command_id != w.intent_id
        || w.intent_state == "fenced"
        || reserve_lifetime(db, &c, now).await? <= now
    {
        return Ok(false);
    }
    if c.pool_grant.is_some() {
        let r = row(db, &w.request_id).await?;
        if r.state != "approved_waiting_executor"
            || r.revision != c.request_revision
            || !pool::command_retained(db, &r, &c, now).await?
        {
            return Ok(false);
        }
        return Ok(sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_assignments a JOIN hagency_agent_v1.devices d ON d.id=a.executor_device_id JOIN hagency_agent_v1.management_agent_requests r ON r.id=a.request_id JOIN hagency_agent_v1.management_contributions co ON co.id=r.pool_contribution_id WHERE a.id=$1 AND a.state='pending_native' AND d.user_id=a.executor_owner_user_id AND d.generation=a.executor_generation AND NOT d.revoked AND co.runtime IN ('codex','claude','octos','antigravity')) AS matched").bind::<Text,_>(id).get_result::<Flag>(db).await?.matched);
    }
    Ok(sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_assignments a JOIN hagency_agent_v1.management_agent_requests r ON r.id=a.request_id JOIN hagency_agent_v1.management_projects p ON p.id=r.plan_id JOIN hagency_agent_v1.management_project_authorities pa ON pa.plan_id=p.id JOIN hagency_agent_v1.users adm ON adm.id=pa.administrator_user_id JOIN hagency_agent_v1.users mgr ON mgr.id=r.manager_user_id JOIN hagency_agent_v1.management_project_setups s ON s.id=r.setup_id JOIN hagency_agent_v1.management_setup_bindings b ON b.setup_id=s.id AND b.revision=s.current_binding_revision JOIN hagency_agent_v1.management_allocations al ON al.id=r.allocation_id JOIN hagency_agent_v1.management_resource_grants g ON g.id=al.grant_id JOIN hagency_agent_v1.management_contributions co ON co.id=g.contribution_id JOIN hagency_agent_v1.devices d ON d.id=a.executor_device_id JOIN hagency_agent_v1.sessions ds ON ds.id=d.session_id JOIN hagency_agent_v1.users own ON own.id=a.executor_owner_user_id JOIN hagency_agent_v1.projects proj ON proj.id=r.domain_project_id JOIN hagency_agent_v1.rooms rm ON rm.room_id=r.room_id AND rm.project_id=proj.id WHERE a.id=$1 AND a.state='pending_native' AND r.state='approved_waiting_executor' AND r.revision=$2 AND r.authority_revision=$3 AND pa.revision=$3 AND pa.administrator_user_id=r.administrator_user_id AND adm.active AND mgr.active AND own.active AND p.state='approved' AND p.manager_user_id=r.manager_user_id AND s.state='ready' AND b.revision=$4 AND b.authority_revision=$3 AND b.allocation_id=al.id AND b.allocation_receipt_digest=r.allocation_receipt_digest AND al.state='reserved' AND al.release_command_id IS NULL AND al.expires_at_ms>$5 AND g.state='active' AND g.expires_at_ms>$5 AND g.receipt_digest=$6 AND co.state='admitted' AND co.runtime IN ('codex','claude','octos','antigravity') AND co.resource_id=$7 AND co.resource_revision=$8 AND co.executor_device_id=a.executor_device_id AND co.executor_generation=a.executor_generation AND g.executor_device_id=a.executor_device_id AND g.executor_generation=a.executor_generation AND d.user_id=a.executor_owner_user_id AND d.generation=a.executor_generation AND NOT d.revoked AND NOT ds.revoked AND proj.active AND rm.active) AS matched")
 .bind::<Text,_>(id).bind::<BigInt,_>(c.request_revision).bind::<BigInt,_>(c.authority_revision).bind::<BigInt,_>(c.setup_binding_revision).bind::<BigInt,_>(now).bind::<Text,_>(&c.grant_receipt_digest).bind::<Text,_>(&c.resource_id).bind::<Text,_>(&c.resource_revision).get_result::<Flag>(db).await?.matched)
}
async fn rights(
    db: &mut AsyncPgConnection,
    p: &Principal,
    w: &Work,
) -> Result<(bool, bool, &'static str)> {
    let r = row(db, &w.request_id).await?;
    if r.pool_contribution_id.is_some() {
        // Keep the existing persisted control-origin vocabulary: the applicant
        // manages this Agent, and its resource owner can only stop execution.
        if p.user_id == r.manager_user_id {
            return Ok((true, true, "manager"));
        }
        if p.user_id == r.administrator_user_id {
            return Ok((false, true, "executor_stop"));
        }
        return Err(Error::NotFound("shared_assignment_not_found"));
    }
    let roles = roles(db, &r.plan_id).await?;
    if p.user_id == r.manager_user_id {
        return Ok((true, true, "manager"));
    }
    if roles.active && roles.administrator_user_id == p.user_id {
        return Ok((true, true, "project_administrator"));
    }
    if owner(w, p).is_ok() {
        return Ok((false, true, "executor_stop"));
    }
    Err(Error::NotFound("shared_assignment_not_found"))
}
/// Where the Agent's current period began (0 when it has none). A message is
/// answered in the period it arrived in.
async fn period_start(db: &mut AsyncPgConnection, id: &str, now: i64) -> Result<i64> {
    Ok(super::super::super::periods::assignment_period(db, id, now)
        .await?
        .map_or(0, |p| p.start_ms as i64))
}
/// Where the current period of the Agent of assignment `id` began (0 when it
/// has none), or `None` when its calendar cannot be read (a time zone that
/// the time zone database no longer knows, say), with a warning naming the
/// Agent. A database failure is returned. No read or poll of another Agent
/// fails for such an Agent: the chat status, a stop, the time bound,
/// admission and the intake page read it as one without periods, and the
/// demand polls pass over it. Its own processes can take no step: the
/// command of each carries the calendar, and each step validates it in full
/// (`invalid_resource_grant_calendar`).
pub(super) async fn readable_period_start(
    db: &mut AsyncPgConnection,
    id: &str,
    now: i64,
) -> Result<Option<i64>> {
    match period_start(db, id, now).await {
        Ok(start) => Ok(Some(start)),
        Err(e @ Error::Database(_)) => Err(e),
        Err(e) => {
            tracing::warn!(
                assignment_id = %id,
                code = %e,
                "The calendar of an Agent cannot be read: it is read as one without periods"
            );
            Ok(None)
        }
    }
}
/// The end the budget queue gave a message, recorded on its intake while the
/// intake still reads as waiting: the queue's end is the message's first,
/// and each later end changes only a message that waits. `{scope}` picks the
/// intake rows. Only the ends the queue writes are recorded (`expired`,
/// `head_changed`): its record also allows `cancelled`, which an intake has no
/// reason for, as migration 000162 copies them.
const BUDGET_ENDS: &str = "UPDATE hagency_agent_v1.management_shared_intake q SET state=CASE t.reason WHEN 'expired' THEN 'expired' ELSE 'blocked' END,reason=CASE t.reason WHEN 'expired' THEN 'event_expired' ELSE t.reason END FROM hagency_agent_v1.management_shared_demands d JOIN hagency_agent_v1.management_shared_budget_demand_terminals t ON t.demand_id=d.id WHERE d.intake_id=q.id AND q.state='pending' AND t.reason IN('expired','head_changed') AND {scope}";
/// Records the budget queue's end of the message of intake `id` on it.
pub(super) async fn record_budget_end(db: &mut AsyncPgConnection, id: &str) -> Result<()> {
    sql_query(BUDGET_ENDS.replace("{scope}", "q.id=$1"))
        .bind::<Text, _>(id)
        .execute(db)
        .await?;
    Ok(())
}
/// Records the ends of waiting messages that a poll comes upon. The chat
/// status reads the same ends without this write (its `lapse`), in the same
/// order. A message the budget queue ended keeps that end; one an older
/// server left waiting is given it here first. Then its room binding gone,
/// then its 24 hours or its period over, then the end the budget queue
/// would give a message v2 started that an applied budget retired. Returns
/// where the Agent's current period began, which those ends were read on.
///
/// An Agent whose calendar cannot be read fails no call: it is read as one
/// without periods, as the chat status reads it. Its messages are given
/// every end but that of their period, and `None` is returned, so that a
/// poll can pass over the Agent. A database failure is returned: it ends
/// the caller's transaction (the time bound's savepoint, for the time
/// bound), and with it every end recorded here.
pub(super) async fn expire(db: &mut AsyncPgConnection, id: &str, now: i64) -> Result<Option<i64>> {
    sql_query(BUDGET_ENDS.replace("{scope}", "q.assignment_id=$1"))
        .bind::<Text, _>(id)
        .execute(db)
        .await?;
    sql_query("UPDATE hagency_agent_v1.management_shared_intake q SET state='cancelled',reason='room_authority_changed' WHERE assignment_id=$1 AND state='pending' AND room_binding_id IS NOT NULL AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.shared_room_memberships m WHERE m.binding_id=q.room_binding_id AND m.binding_generation=q.room_binding_generation)").bind::<Text,_>(id).execute(db).await?;
    sql_query("UPDATE hagency_agent_v1.management_shared_intake SET state='expired',reason='event_expired' WHERE assignment_id=$1 AND state='pending' AND expires_at_ms<=$2").bind::<Text,_>(id).bind::<BigInt,_>(now).execute(db).await?;
    let start = readable_period_start(db, id, now).await?;
    if let Some(start) = start {
        sql_query("UPDATE hagency_agent_v1.management_shared_intake SET state='expired',reason='event_expired' WHERE assignment_id=$1 AND state='pending' AND received_at_ms<$2").bind::<Text,_>(id).bind::<BigInt,_>(start).execute(db).await?;
    }
    super::demands::budget::end_retired_starts(db, id, now, start.unwrap_or(0)).await?;
    Ok(start)
}
// Match the updates in expire, including budget ends and retired starts.
async fn needs_expiry(db: &mut AsyncPgConnection, id: &str, now: i64) -> Result<bool> {
    let start = readable_period_start(db, id, now).await?;
    let retired = super::demands::budget::RETIRED_STARTS;
    Ok(sql_query(format!("SELECT EXISTS(
        SELECT 1 FROM hagency_agent_v1.management_shared_intake q
        WHERE q.assignment_id=$1 AND q.state='pending' AND (
            q.expires_at_ms<=$2 OR q.received_at_ms<$4
            OR (q.room_binding_id IS NOT NULL AND NOT EXISTS(
                SELECT 1 FROM hagency_agent_v1.shared_room_memberships m
                WHERE m.binding_id=q.room_binding_id AND m.binding_generation=q.room_binding_generation))
            OR EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demands d
                JOIN hagency_agent_v1.management_shared_budget_demand_terminals t ON t.demand_id=d.id
                WHERE d.intake_id=q.id AND t.reason IN ('expired','head_changed'))
        )) OR EXISTS({retired}) AS matched"))
        .bind::<Text,_>(id).bind::<BigInt,_>(now).bind::<BigInt,_>(start.unwrap_or(0))
        .bind::<Nullable<BigInt>,_>(start).get_result::<Flag>(db).await?.matched)
}

/// Names in a warning each message of assignment `id` that a stop ends
/// although its Agent's calendar cannot be read: its period may have been
/// over already, and the stop ends it as `explicit_stop`. Each is named by
/// its room, event and Agent, never by its body.
async fn unrecorded_ends(db: &mut AsyncPgConnection, id: &str) -> Result<()> {
    #[derive(QueryableByName)]
    struct Waiting {
        #[diesel(sql_type = Text)]
        room_id: String,
        #[diesel(sql_type = Text)]
        event_id: String,
    }
    let waiting = sql_query("SELECT coalesce(event_payload::jsonb->>'room_id','') AS room_id,event_id FROM hagency_agent_v1.management_shared_intake WHERE assignment_id=$1 AND state='pending' ORDER BY received_at_ms,id")
        .bind::<Text, _>(id)
        .load::<Waiting>(db)
        .await?;
    for w in waiting {
        tracing::warn!(
            assignment_id = %id,
            room_id = %w.room_id,
            event_id = %w.event_id,
            "A stop ends a waiting message whose period end could not be read"
        );
    }
    Ok(())
}
async fn replay(
    db: &mut AsyncPgConnection,
    p: &Principal,
    id: &str,
    input: &SharedControlInput,
    digest: &str,
) -> Result<Option<SharedControlResult>> {
    let (device, _) = device(p)?;
    #[derive(QueryableByName)]
    struct Saved {
        #[diesel(sql_type=Text)]
        assignment_id: String,
        #[diesel(sql_type=Text)]
        input_digest: String,
        #[diesel(sql_type=Text)]
        result: String,
    }
    let saved=sql_query("SELECT assignment_id,input_digest,result FROM hagency_agent_v1.management_shared_control_commands WHERE actor_user_id=$1 AND device_id=$2 AND command_id=$3").bind::<Text,_>(&p.user_id).bind::<Text,_>(device).bind::<Text,_>(&input.command_id).get_result::<Saved>(db).await.optional()?;
    match saved {
        None => Ok(None),
        Some(s) => {
            if s.assignment_id != id || s.input_digest != digest {
                return Err(Error::Conflict("shared_control_command_conflict"));
            }
            let mut v: SharedControlResult = decode(&s.result)?;
            v.control = control(db, id).await?.view();
            Ok(Some(v))
        }
    }
}
impl DomainStore {
    pub async fn shared_run_control_readiness(
        &self,
        p: &Principal,
        policy: &ManagementPolicy,
        id: &str,
    ) -> Result<crate::management_shared_demand_types::SharedRunControlReadiness> {
        key(id)?;
        self.db
            .read_transaction(async |db: &mut AsyncPgConnection| {
                Self::authorize_identity(db, p, 0).await?;
                let w = assignment(db, id).await?;
                let (run, stop, _) = rights(db, p, &w).await?;
                let control = control(db, id).await?.view();
                let now = clock(db).await?;
                let reason = if !run {
                    Some("role_required")
                } else if !policy.shared_durable_intake() {
                    Some("intake_disabled")
                } else if !retainable(db, id, &w, &self.server, now).await? {
                    Some("assignment_authority_changed")
                } else if control.mode == "running" {
                    Some("already_running")
                } else {
                    None
                };
                Ok(
                    crate::management_shared_demand_types::SharedRunControlReadiness {
                        control,
                        can_run: reason.is_none(),
                        can_stop: stop,
                        requires_local_stop: owner(&w, p).is_ok(),
                        run_blocking_reason: reason.map(str::to_owned),
                        intake_enabled: policy.shared_durable_intake(),
                        automatic_delivery_enabled: policy.shared_automatic_delivery(),
                    },
                )
            })
            .await
    }
    pub async fn shared_run_control(&self, p: &Principal, id: &str) -> Result<SharedRunControl> {
        key(id)?;
        self.db
            .read_transaction(async |db: &mut AsyncPgConnection| {
                Self::authorize_identity(db, p, 0).await?;
                let w = assignment(db, id).await?;
                rights(db, p, &w).await?;
                Ok(control(db, id).await?.view())
            })
            .await
    }
    pub async fn change_shared_run_control(
        &self,
        p: &Principal,
        policy: &ManagementPolicy,
        id: &str,
        input: SharedControlInput,
        gateway: &Gateway,
    ) -> Result<SharedControlResult> {
        key(id)?;
        input.validate()?;
        let digest = allocation_digest(&input)?;
        let observed = if input.mode == "running" {
            let m = {
                let prepared = self
                    .db
                    .read_transaction(async |db: &mut AsyncPgConnection| {
                        Self::authorize_identity(db, p, 0).await?;
                        let w = assignment(db, id).await?;
                        let (start, ..) = rights(db, p, &w).await?;
                        if let Some(saved) = replay(db, p, id, &input, &digest).await? {
                            return Ok(Err(saved));
                        }
                        if !start {
                            return Err(Error::Unauthorized(
                                "shared_run_manager_or_project_administrator_required",
                            ));
                        }
                        if !policy.shared_durable_intake() {
                            return Err(Error::Unavailable("shared_durable_intake_unavailable"));
                        }
                        let now = clock(db).await?;
                        if !retainable(db, id, &w, &self.server, now).await? {
                            return Err(Error::Conflict("shared_assignment_authority_changed"));
                        }
                        Ok(Ok(member(db, id).await?))
                    })
                    .await?;
                match prepared {
                    Err(saved) => return Ok(saved),
                    Ok(m) => m,
                }
            };
            Some(
                gateway
                    .shared_delivery(
                        &m.room_id,
                        &m.space_id,
                        &m.manager_mxid,
                        &m.manager_mxid,
                        &m.puppet_mxid,
                    )
                    .await?,
            )
        } else {
            None
        };
        self.db.write_transaction(async|db:&mut AsyncPgConnection|{
   Self::authorize(db,p,0).await?;let w=assignment(db,id).await?;let (start,stop,origin)=rights(db,p,&w).await?;
   if let Some(saved)=replay(db,p,id,&input,&digest).await?{return Ok(saved);}
   if input.mode=="running"&&!start||input.mode=="paused"&&!stop{return Err(Error::Unauthorized("shared_run_control_forbidden"));}
   let old=control(db,id).await?;if old.revision!=input.expected_revision{return Err(Error::Conflict("shared_control_revision_changed"));}
   let now=clock(db).await?;if input.mode=="running"{if !policy.shared_durable_intake(){return Err(Error::Unavailable("shared_durable_intake_unavailable"));}
   if !retainable(db,id,&w,&self.server,now).await?{return Err(Error::Conflict("shared_assignment_authority_changed"));}facts(&member(db,id).await?,observed.as_ref().unwrap())?;}
   // A stop ends every message that waits (migration 000119). What a poll
   // would record now is recorded first: the budget queue's end (also the
   // one it would give a message v2 started that an applied budget
   // retired), its room binding gone, its 24 hours or its period over. So
   // a stop does not replace an end that the chat status already reads: a
   // message has one end, its first. An Agent whose calendar cannot be
   // read is stopped all the same, read as one without periods, as the
   // chat status reads it: what still waits then ends at the stop, and each
   // such message is named in a warning. A database failure ends the
   // transaction.
   if input.mode=="paused"&&old.mode!=input.mode&&expire(db,id,now).await?.is_none(){unrecorded_ends(db,id).await?;}
   // Repeated Start does not reset the receive-time floor or discard messages.
   if old.mode!=input.mode { sql_query("UPDATE hagency_agent_v1.management_shared_controls SET revision=revision+1,mode=$2,running_since_ms=$3,updated_at_ms=$4,origin=$5 WHERE assignment_id=$1").bind::<Text,_>(id).bind::<Text,_>(&input.mode).bind::<Nullable<BigInt>,_>((input.mode=="running").then_some(now)).bind::<BigInt,_>(now).bind::<Text,_>(origin).execute(db).await?; }
   let current=control(db,id).await?.view();let result=SharedControlResult{command_id:input.command_id.clone(),applied_revision:current.revision,control:current};
   sql_query("INSERT INTO hagency_agent_v1.management_shared_control_commands(actor_user_id,device_id,command_id,assignment_id,input_digest,result) VALUES($1,$2,$3,$4,$5,$6)").bind::<Text,_>(&p.user_id).bind::<Text,_>(device(p)?.0).bind::<Text,_>(&input.command_id).bind::<Text,_>(id).bind::<Text,_>(&digest).bind::<Text,_>(wire(&result)?).execute(db).await?;Self::audit(db,p,"shared.run.control",id,now).await?;Ok(result)
  }).await
    }
    pub async fn shared_intake_history(
        &self,
        p: &Principal,
        id: &str,
        q: SharedIntakeQuery,
    ) -> Result<SharedIntakePage> {
        key(id)?;
        if let Some(after) = &q.after {
            key(after)?;
        }
        let authorize = async |db: &mut AsyncPgConnection| {
            Self::authorize_identity(db, p, 0).await?;
            let work = assignment(db, id).await?;
            rights(db, p, &work).await?;
            clock(db).await
        };
        let page = async |db: &mut AsyncPgConnection, now| {
            let mut rows = sql_query("SELECT * FROM hagency_agent_v1.management_shared_intake WHERE assignment_id=$1 AND ($2::text IS NULL OR id>$2) ORDER BY id LIMIT 17")
                .bind::<Text,_>(id).bind::<Nullable<Text>,_>(q.after.as_deref()).load::<Intake>(db).await?;
            let more = rows.len() > 16;
            rows.truncate(16);
            let next_after = more.then(|| rows.last().unwrap().id.clone());
            let reason = worker_protocol::assignment_reason(db, id, now).await?;
            let items = rows
                .into_iter()
                .map(|row| {
                    let mut item = row.view();
                    if item.state == "pending" && reason.is_some() {
                        item.state = "blocked".into();
                        item.reason = reason.clone();
                    }
                    item
                })
                .collect();
            Ok(SharedIntakePage { items, next_after })
        };
        let fresh = self
            .db
            .read_transaction(async |db| {
                let now = authorize(db).await?;
                if needs_expiry(db, id, now).await? {
                    return Ok(None);
                }
                page(db, now).await.map(Some)
            })
            .await?;
        if let Some(page) = fresh {
            return Ok(page);
        }
        self.db
            .write_transaction(async |db| {
                let now = authorize(db).await?;
                expire(db, id, now).await?;
                page(db, now).await
            })
            .await
    }
    pub(crate) async fn retain_shared_event(
        &self,
        event: &RoutedEvent,
        received: i64,
        gateway: &Gateway,
    ) -> Result<()> {
        self.retain_shared_event_for(event, received, gateway, None)
            .await
    }
    pub(super) async fn retain_shared_event_for(
        &self,
        event: &RoutedEvent,
        received: i64,
        gateway: &Gateway,
        target: Option<&str>,
    ) -> Result<()> {
        if (event.encrypted && target.is_none())
            || event.is_edit
            || event.body.is_empty()
            || event.body.len() > MAX_SHARED_TEXT
        {
            return Ok(());
        }
        if received <= 0
            || !event.event_id.starts_with('$')
            || event.event_id.len() > 255
            || !event.room_id.starts_with('!')
            || event.room_id.len() > 255
            || !event.sender_mxid.starts_with('@')
            || event.sender_mxid.len() > 255
            || event
                .thread_root
                .as_ref()
                .is_some_and(|s| !s.starts_with('$') || s.len() > 255)
        {
            return Err(Error::Invalid("invalid_shared_intake_event"));
        }
        let payload = serde_json::to_string(event)
            .map_err(|_| Error::Invalid("invalid_shared_intake_event"))?;
        let digest = allocation_digest(event)?;
        let mut after = String::new();
        let mut retry = false;
        loop {
            let ids = {
                self.db.transaction(async |db| {
                    let conflict=sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_intake WHERE event_id=$1 AND event_digest<>$2 AND ($3::text IS NULL OR assignment_id=$3)) AS matched").bind::<Text,_>(&event.event_id).bind::<Text,_>(&digest).bind::<Nullable<Text>,_>(target).get_result::<Flag>(db).await?.matched;
                    if conflict {
                        return Err(Error::Conflict("shared_event_changed"));
                    }
                    let mentions = event
                        .mentioned_mxids
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>();
                    Ok(sql_query("SELECT a.id FROM hagency_agent_v1.management_shared_assignments a JOIN hagency_agent_v1.shared_room_memberships m ON m.assignment_id=a.id JOIN hagency_agent_v1.management_agent_requests r ON r.id=a.request_id JOIN hagency_agent_v1.users u ON u.id=a.manager_user_id JOIN hagency_agent_v1.management_shared_controls c ON c.assignment_id=a.id WHERE a.id>$5 AND ($6::text IS NULL OR a.id=$6) AND m.room_id=$1 AND (m.puppet_mxid=ANY($3) OR (r.pool_contribution_id IS NOT NULL AND m.space_id='' AND u.mxid=$2)) AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_intake q WHERE q.assignment_id=a.id AND q.event_id=$4) ORDER BY a.id LIMIT 32").bind::<Text,_>(&event.room_id).bind::<Text,_>(&event.sender_mxid).bind::<Array<Text>,_>(mentions).bind::<Text,_>(&event.event_id).bind::<Text,_>(&after).bind::<Nullable<Text>,_>(target).load::<Id>(db).await?)
                }).await?
            };
            let more = ids.len() == 32;
            if let Some(last) = ids.last() {
                after = last.id.clone();
            }
            for id in &ids {
                let (m, expired_before_observation, control_revision) = {
                    self.db
                        .transaction(async |db| {
                            let expired = received <= clock(db).await? - TTL;
                            let revision = control(db, &id.id).await?.revision;
                            Ok((
                                member_for(db, &id.id, &event.room_id).await,
                                expired,
                                revision,
                            ))
                        })
                        .await?
                };
                // An already-expired original event needs no remote room proof.
                // Persist expiry even during an extended Matrix outage.
                let observed = if expired_before_observation {
                    None
                } else {
                    match m {
                        Ok(m) => match gateway
                            .shared_delivery(
                                &m.room_id,
                                &m.space_id,
                                &m.manager_mxid,
                                &event.sender_mxid,
                                &m.puppet_mxid,
                            )
                            .await
                        {
                            Ok(v) => Some(v),
                            Err(_) => {
                                retry = true;
                                continue;
                            }
                        },
                        Err(Error::NotFound(_)) => None,
                        Err(e) => return Err(e),
                    }
                };
                let result = self.db.write_transaction(async|db:&mut AsyncPgConnection|{
    let now=clock(db).await?;if received>now{return Err(Error::Unavailable("shared_intake_clock_changed"));}
    if expired_before_observation && received>now-TTL { return Err(Error::Unavailable("shared_intake_clock_changed")); }
    if sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_intake WHERE event_id=$1 AND event_digest<>$2 AND ($3::text IS NULL OR assignment_id=$3)) AS matched").bind::<Text,_>(&event.event_id).bind::<Text,_>(&digest).bind::<Nullable<Text>,_>(target).get_result::<Flag>(db).await?.matched { return Err(Error::Conflict("shared_event_changed")); }
    let old=sql_query("SELECT * FROM hagency_agent_v1.management_shared_intake WHERE assignment_id=$1 AND event_id=$2").bind::<Text,_>(&id.id).bind::<Text,_>(&event.event_id).get_result::<Intake>(db).await.optional()?;
    if let Some(old)=old {if old.event_digest!=digest||old.event_payload!=payload{return Err(Error::Conflict("shared_event_changed"));}return Ok(());}
    if let (Ok(m),Some(f))=(member_for(db,&id.id,&event.room_id).await,observed.as_ref())
        && (!f.requester_in_room || !m.addressed_by(&event.sender_mxid,&event.mentioned_mxids,f.requires_mention)) {return Ok(());}
    let room_ok=match member_for(db,&id.id,&event.room_id).await {Ok(m)=>observed.as_ref().is_some_and(|f|facts(&m,f).is_ok()&&f.encrypted==event.encrypted&&m.addressed_by(&event.sender_mxid,&event.mentioned_mxids,f.requires_mention))&&m.room_id==event.room_id,Err(Error::NotFound(_))=>false,Err(e)=>return Err(e)};
    let ctl=control(db,&id.id).await?;let w=assignment(db,&id.id).await?;let start=expire(db,&id.id,now).await?.unwrap_or(0);
    let old_work=sql_query("SELECT w.payload FROM hagency_agent_v1.management_shared_event_pins p JOIN hagency_agent_v1.management_shared_work w ON w.id=p.work_id WHERE p.assignment_id=$1 AND p.event_id=$2").bind::<Text,_>(&id.id).bind::<Text,_>(&event.event_id).get_result::<Json>(db).await.optional()?;
    if let Some(old)=&old_work {let v:SharedWorkItem=decode(&old.payload)?;if v.room_id!=event.room_id||v.requester_mxid!=event.sender_mxid||v.body!=event.body||v.thread_root!=event.thread_root.as_deref().unwrap_or(&event.event_id){return Err(Error::Conflict("shared_event_changed"));}}
    // An encrypted message is admitted from its candidate, which recorded
    // the run control it arrived under. It is given the end its candidate
    // reads in the chat status, the end a message in the clear was given at
    // the same step: at its receipt, while its Agent did not run; or by a
    // stop since, which ends a message that waits (migration 000119): its
    // Agent does not run now, or its run control is not the one it arrived
    // under (without a recorded one: its run began after the message
    // arrived). Then, as for every message, its 24 hours or its period are
    // over: a message is answered in the period it arrived in, and one read
    // after its period turned is recorded so at once, not left to the next
    // poll.
    let arrived=if event.encrypted {sql_query("SELECT receipt_reason AS reason,control_revision AS revision FROM hagency_agent_v1.management_shared_e2ee_candidates WHERE assignment_id=$1 AND event_id=$2").bind::<Text,_>(&id.id).bind::<Text,_>(&event.event_id).get_result::<Arrival>(db).await.optional()?}else{None};
    let arrived=arrived.and_then(|a|{let stopped=ctl.mode!="running"||match a.revision {Some(revision)=>revision!=ctl.revision,None=>ctl.running_since_ms.is_some_and(|since|received<=since)};a.reason.or_else(||stopped.then(||"explicit_stop".to_owned()))});
    let (state,reason)=if old_work.is_some(){("legacy_delivered",Some("already_delivered"))}else if let Some(end)=&arrived{(if matches!(end.as_str(),"explicit_stop"|"before_running_intent"){"cancelled"}else{"paused"},Some(end.as_str()))}else if received<=now-TTL||received<start{("expired",Some("event_expired"))}else if ctl.revision!=control_revision{("cancelled",Some("run_control_changed"))}else if !retainable(db,&id.id,&w,&self.server,now).await?{("blocked",Some("assignment_authority_changed"))}else if !room_ok{("blocked",Some("room_authority_changed"))}else if ctl.mode=="manual"{("paused",Some("manual_start_required"))}else if ctl.mode=="paused"{("paused",Some("paused_at_receipt"))}else if received<=ctl.running_since_ms.unwrap(){("cancelled",Some("before_running_intent"))}else{("pending",None)};
    let full=sql_query("SELECT count(*)>=10000 OR ($2 AND count(*) FILTER(WHERE state='pending')>=100) AS matched FROM hagency_agent_v1.management_shared_intake WHERE assignment_id=$1").bind::<Text,_>(&id.id).bind::<Bool,_>(state=="pending").get_result::<Flag>(db).await?.matched;
    if full{return Err(Error::Unavailable("shared_intake_capacity"));}
    sql_query("INSERT INTO hagency_agent_v1.management_shared_intake(id,assignment_id,event_id,event_payload,event_digest,control_revision,received_at_ms,expires_at_ms,state,reason,room_binding_id,room_binding_generation) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,(SELECT binding_id FROM hagency_agent_v1.shared_room_memberships WHERE assignment_id=$2 AND room_id=$4::jsonb->>'room_id'),(SELECT binding_generation FROM hagency_agent_v1.shared_room_memberships WHERE assignment_id=$2 AND room_id=$4::jsonb->>'room_id'))").bind::<Text,_>(format!("sin_{}",entity_id()?)).bind::<Text,_>(&id.id).bind::<Text,_>(&event.event_id).bind::<Text,_>(&payload).bind::<Text,_>(&digest).bind::<BigInt,_>(ctl.revision).bind::<BigInt,_>(received).bind::<BigInt,_>(received.checked_add(TTL).ok_or(Error::Invalid("invalid_shared_intake_event"))?).bind::<Text,_>(state).bind::<Nullable<Text>,_>(reason).execute(db).await?;Ok(())
   }).await;
                match result {
                    Ok(()) => (),
                    Err(Error::Unavailable(_)) => retry = true,
                    Err(e) => return Err(e),
                }
            }
            if !more {
                break;
            }
        }
        if retry {
            Err(Error::Unavailable("shared_intake_retry_required"))
        } else {
            Ok(())
        }
    }
}
