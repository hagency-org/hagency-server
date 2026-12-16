//! One immutable retained event/head -> one original native start and work.
use super::*;
use crate::management_shared_attempt_types::SharedAttemptDelivery;
use crate::management_shared_demand_types::*;
use crate::management_shared_execution_types::SharedWorkItem;
#[path = "management_shared_budget_demands.rs"]
pub(super) mod budget;
#[path = "management_shared_demand_retries.rs"]
mod retries;
#[path = "management_shared_session_route.rs"]
mod session_route;
#[path = "management_shared_demand_start.rs"]
mod start;
// Decode only server-owned retained bytes, never an external AS authority.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RetainedEvent {
    event_id: String,
    room_id: String,
    sender_mxid: String,
    body: String,
    mentioned_mxids: std::collections::BTreeSet<String>,
    thread_root: Option<String>,
    encrypted: bool,
    is_edit: bool,
}
#[derive(QueryableByName)]
struct Queued {
    #[diesel(sql_type=Text)]
    id: String,
    #[diesel(sql_type=Text)]
    assignment_id: String,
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
}
#[derive(QueryableByName)]
struct Demand {
    #[diesel(sql_type=Text)]
    id: String,
    #[diesel(sql_type=Text)]
    intake_id: String,
    #[diesel(sql_type=Text)]
    payload: String,
    #[diesel(sql_type=Text)]
    digest: String,
}
#[derive(QueryableByName)]
struct Started {
    #[diesel(sql_type=Text)]
    runtime_id: String,
    #[diesel(sql_type=Text)]
    payload: String,
    #[diesel(sql_type=Text)]
    digest: String,
}
fn enabled_demand(p: &ManagementPolicy) -> Result<()> {
    attempts::fresh_enabled(p)?;
    if !p.shared_durable_intake() || !p.shared_demands() {
        return Err(Error::Unavailable("shared_demand_issuance_unavailable"));
    }
    Ok(())
}
async fn queued(db: &mut AsyncPgConnection, id: &str) -> Result<Queued> {
    sql_query("SELECT * FROM hagency_agent_v1.management_shared_intake WHERE id=$1")
        .bind::<Text, _>(id)
        .get_result(db)
        .await
        .map_err(hidden)
}
async fn load(db: &mut AsyncPgConnection, id: &str) -> Result<Demand> {
    sql_query("SELECT * FROM hagency_agent_v1.management_shared_demands WHERE id=$1")
        .bind::<Text, _>(id)
        .get_result(db)
        .await
        .map_err(hidden)
}
fn offer(d: &Demand, q: &Queued) -> Result<SharedDemandOffer> {
    let o: SharedDemandOffer = decode(&d.payload)?;
    o.validate()?;
    if o.demand_id != d.id
        || o.assignment_id != q.assignment_id
        || o.event_id != q.event_id
        || o.event_digest != q.event_digest
        || o.control_revision != q.control_revision
        || o.received_at_ms != q.received_at_ms
        || allocation_digest(&o)? != d.digest
    {
        return Err(Error::Conflict("shared_demand_changed"));
    }
    Ok(o)
}
async fn started(db: &mut AsyncPgConnection, id: &str) -> Result<Option<Started>> {
    Ok(sql_query("SELECT runtime_id,payload,digest FROM hagency_agent_v1.management_shared_demand_starts WHERE demand_id=$1").bind::<Text,_>(id).get_result(db).await.optional()?)
}
pub(super) async fn binding(
    db: &mut AsyncPgConnection,
    id: &str,
) -> Result<Option<SharedDemandBinding>> {
    let row = sql_query("SELECT runtime_id,payload,digest FROM hagency_agent_v1.management_shared_demand_bindings WHERE demand_id=$1")
        .bind::<Text,_>(id).get_result::<Started>(db).await.optional()?;
    let Some(row) = row else { return Ok(None) };
    let value: SharedDemandBinding = decode(&row.payload)?;
    if value.demand_id != id
        || value.runtime_command_id != row.runtime_id
        || allocation_digest(&value)? != row.digest
    {
        return Err(Error::Conflict("shared_binding_changed"));
    }
    Ok(Some(value))
}
async fn head(db: &mut AsyncPgConnection, id: &str) -> Result<Option<Runtime>> {
    let i=sql_query("SELECT id FROM hagency_agent_v1.management_shared_runtimes WHERE assignment_id=$1 AND NOT issuance_void ORDER BY coalesce((payload::jsonb->>'processAttempt')::bigint,1) DESC LIMIT 1").bind::<Text,_>(id).get_result::<Id>(db).await.optional()?;
    match i {
        Some(i) => Ok(Some(runtime(db, &i.id).await?)),
        None => Ok(None),
    }
}
async fn period_start(db: &mut AsyncPgConnection, id: &str) -> Result<i64> {
    let now = clock(db).await?;
    Ok(super::super::super::periods::assignment_period(db, id, now)
        .await?
        .map_or(0, |p| p.start_ms as i64))
}
/// The next event to offer. A blocked event already has its own status and
/// notice, so it must not hold back later events for the rest of the period.
async fn oldest(db: &mut AsyncPgConnection, id: &str, revision: i64) -> Result<Option<Queued>> {
    let start = period_start(db, id).await?;
    Ok(sql_query("SELECT q.* FROM hagency_agent_v1.management_shared_intake q WHERE q.assignment_id=$1 AND q.control_revision=$2 AND q.received_at_ms>=$3 AND q.state='pending' ORDER BY received_at_ms,id LIMIT 1").bind::<Text,_>(id).bind::<BigInt,_>(revision).bind::<BigInt,_>(start).get_result(db).await.optional()?)
}
async fn known(db: &mut AsyncPgConnection, id: &str) -> Result<i64> {
    let start = period_start(db, id).await?;
    Ok(sql_query("SELECT LEAST(coalesce(sum(w.known_consumed_tokens),0),9007199254740992)::bigint AS now FROM hagency_agent_v1.management_shared_work w JOIN hagency_agent_v1.management_shared_runtimes r ON r.id=w.runtime_id WHERE r.assignment_id=$1 AND w.created_at_ms>=$2").bind::<Text,_>(id).bind::<BigInt,_>(start).get_result::<Clock>(db).await?.now)
}
async fn block(
    db: &mut AsyncPgConnection,
    d: &Demand,
    q: &Queued,
    reason: &str,
    payload: &str,
) -> Result<()> {
    let old = sql_query(
        "SELECT payload FROM hagency_agent_v1.management_shared_demand_blocks WHERE demand_id=$1",
    )
    .bind::<Text, _>(&d.id)
    .get_result::<Json>(db)
    .await
    .optional()?;
    if let Some(old) = old {
        if old.payload != payload {
            return Err(Error::Conflict("shared_demand_block_changed"));
        }
        return Ok(());
    }
    // Once a budget was applied to its Agent, a message v2 had started ends
    // because of that budget (`budget_applied`), whatever ends it: the status
    // reads that end from the budget's application on, and the budget's
    // queue records it as `head_changed` (what every computer keeps of that
    // queue). Its block says so too, so the message reads one way whichever
    // record ends it first. One that ended before keeps its own cause.
    let retired = reason == "head_changed" && started(db, &d.id).await?.is_some() && {
        let request = intake::assignment(db, &q.assignment_id).await?.request_id;
        has_applied_budget(db, &request).await?
    };
    let payload = if retired {
        "\"budget_applied\""
    } else {
        payload
    };
    sql_query("INSERT INTO hagency_agent_v1.management_shared_demand_blocks VALUES($1,$2,$3,$4)")
        .bind::<Text, _>(&d.id)
        .bind::<Text, _>(reason)
        .bind::<Text, _>(payload)
        .bind::<Text, _>(hash(payload))
        .execute(db)
        .await?;
    if q.state == "pending" {
        sql_query("UPDATE hagency_agent_v1.management_shared_intake SET state='blocked',reason=$2 WHERE id=$1").bind::<Text,_>(&q.id).bind::<Text,_>(reason).execute(db).await?;
    }
    // A message given back to the queue that ends is reported, as its
    // release was: by ids and the block's reason. (A budget block is not an
    // end: the message goes on when allowance is granted.)
    if reason == "head_changed" && released(db, &d.id).await? {
        note_end(&d.id, serde_json::from_str::<String>(payload).ok());
    }
    Ok(())
}
/// Reports the end of a message given back to the queue, by its demand id and
/// the cause, once the transaction commits.
fn note_end(demand: &str, reason: Option<String>) {
    crate::database::after_commit(crate::database::ReofferNote {
        kind: "ended".into(),
        demand: Some(demand.into()),
        reason,
        ..Default::default()
    });
}
async fn status(db: &mut AsyncPgConnection, d: &Demand) -> Result<SharedDemandStatus> {
    let q = queued(db, &d.intake_id).await?;
    let o = offer(d, &q)?;
    let s = retries::latest_start(db, &d.id).await?;
    let offered = retries::offered(db, &d.id).await?;
    let b = binding(db, &d.id).await?;
    let reason=sql_query("SELECT reason AS payload FROM hagency_agent_v1.management_shared_demand_blocks WHERE demand_id=$1").bind::<Text,_>(&d.id).get_result::<Json>(db).await.optional()?;
    let state = if b.is_some() {
        "bound".into()
    } else if let Some(r) = reason {
        r.payload
    } else if q.state != "pending" {
        q.state
    } else if offered.is_some() {
        "retry_offered".into()
    } else if s.is_some() {
        "start_committed".into()
    } else {
        "offered".into()
    };
    let retry = offered
        .as_ref()
        .map(|r| r.retry)
        .or_else(|| s.as_ref().map(|s| s.retry).filter(|n| *n > 0));
    Ok(SharedDemandStatus {
        offer: o,
        demand_digest: d.digest.clone(),
        state,
        runtime_command_id: s
            .map(|s| s.runtime_id)
            .or_else(|| b.as_ref().map(|b| b.runtime_command_id.clone())),
        binding: b,
        retry,
    })
}
/// The status an executor can read. One that does not take messages back
/// never sees one that was (a downgrade): an unbound message that a process
/// gave back ends as before (head_changed, `reoffer_unsupported`), whether or
/// not a retry was opened or started for it. Nor does any executor see one
/// given back, or with a retry offered, whose sender has recorded that they
/// sent it again to its Agent (`sent_again`): it ends as if its executor had
/// not asked for the retry (head_changed, `retry_not_requested`), as the
/// copy runs instead.
/// One that does not run retries never sees `retry_offered` or `retry`: an
/// unbound retry it cannot finish ends the event as before (head_changed,
/// `retry_unsupported`), and a bound one reads as bound. A status of a
/// stopped Run is left as it is.
async fn visible(
    db: &mut AsyncPgConnection,
    d: &Demand,
    retries: bool,
    reoffers: bool,
) -> Result<SharedDemandStatus> {
    let mut s = status(db, d).await?;
    if s.binding.is_none() && matches!(s.state.as_str(), "retry_offered" | "start_committed") {
        let end = if !reoffers && released(db, &d.id).await? {
            Some("\"reoffer_unsupported\"")
        } else if (s.state == "retry_offered" || released(db, &d.id).await?)
            && sent_again(db, &d.intake_id).await?
        {
            Some("\"retry_not_requested\"")
        } else if !retries && s.retry.is_some() {
            Some("\"retry_unsupported\"")
        } else {
            None
        };
        if let Some(payload) = end {
            let q = queued(db, &d.intake_id).await?;
            let running = sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_controls c WHERE c.assignment_id=$1 AND c.mode='running' AND c.revision=$2) AS matched")
                .bind::<Text, _>(&q.assignment_id).bind::<BigInt, _>(q.control_revision).get_result::<Flag>(db).await?.matched;
            if running {
                block(db, d, &q, "head_changed", payload).await?;
                s = status(db, d).await?;
            }
        }
    }
    if !retries {
        s.retry = None;
    }
    Ok(s)
}
/// A process gave this demand's message back at its fence.
async fn released(db: &mut AsyncPgConnection, id: &str) -> Result<bool> {
    Ok(sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demand_released_bindings WHERE demand_id=$1) AS matched")
        .bind::<Text, _>(id).get_result::<Flag>(db).await?.matched)
}
/// The sender of the message of intake `id` has recorded that they sent it
/// again to its Agent (migration 2026-11-30-000166): a copy is on its way to
/// the Agent as a new message, so the message itself is never retried. It is
/// not given back at its process's fence (`release_terms`), and no retry is
/// opened for it: it ends as if its executor had not asked for one
/// (`retry_not_requested`). One given back, or with a retry offered, before
/// the record ends so when it is next read, and its retry's start is refused.
/// The status offers a copy only of a message that has ended, which none of
/// these has, so such a record was made outside that offer. The record is
/// read on the Agent's Matrix ID, as the status reads it.
async fn sent_again(db: &mut AsyncPgConnection, id: &str) -> Result<bool> {
    Ok(sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_intake i \
        JOIN hagency_agent_v1.management_agent_matrix mx ON mx.assignment_id=i.assignment_id \
        JOIN hagency_agent_v1.management_shared_sent_again s ON s.room_id=i.event_payload::jsonb->>'room_id' \
          AND s.event_id=i.event_id AND s.agent_mxid=mx.puppet_mxid AND s.sender_mxid=i.event_payload::jsonb->>'sender_mxid' \
        WHERE i.id=$1) AS matched")
        .bind::<Text, _>(id).get_result::<Flag>(db).await?.matched)
}
#[derive(QueryableByName)]
struct Holder {
    #[diesel(sql_type = Nullable<Text>)]
    assignment: Option<String>,
}
/// Sets the terms on which the database gives back the messages of process
/// `runtime` that never began, at the fence the caller makes next (migration
/// 2026-12-01-000169). A message is given back only while its Agent serves by
/// the one rule the chat status reads, on the reservation the message was
/// given. The rule has two parts: the database reads its own
/// (`shared_agent_serves()`), at the time the terms carry, and the service's
/// part is its check of the reservation (`intake::stands`), which the terms
/// say held at that time. So the terms are the process, the reservation and
/// the service's clock, set only while the switch is on, the process holds a
/// message that its sender has not recorded as sent again to its Agent
/// (`sent_again`: the copy runs instead), and the reservation stands;
/// otherwise they are empty, and nothing is given back. A fence that the
/// service does not make after setting them (a Stop, a withdrawal, a replaced
/// ledger, all of which end the Agent's service first) gives nothing back. A
/// failed check gives nothing back either, and never stands in the way of the
/// fence: the checks run under a savepoint, so one that fails in the database
/// rolls back alone, and leaves the caller's transaction, which makes the
/// fence, as it was.
pub(super) async fn release_terms(
    db: &mut AsyncPgConnection,
    runtime: &str,
    server: &str,
) -> Result<()> {
    let checked = crate::database::savepoint(db, async |db: &mut AsyncPgConnection| {
        checked_terms(db, runtime, server).await
    })
    .await;
    let terms = checked.unwrap_or_else(|error| {
        tracing::warn!(
            runtime_id = %runtime,
            code = %error,
            "Shared release check failed; nothing is given back"
        );
        String::new()
    });
    sql_query("SELECT set_config('hagency.shared_release',$1,true)")
        .bind::<Text, _>(terms)
        .execute(db)
        .await?;
    Ok(())
}
/// The terms of `release_terms`, or none (empty) when nothing is given back.
async fn checked_terms(db: &mut AsyncPgConnection, runtime: &str, server: &str) -> Result<String> {
    let holder = sql_query(
        "SELECT (SELECT r.assignment_id FROM hagency_agent_v1.management_shared_runtimes r \
          WHERE r.id=$1 AND current_setting('hagency.shared_demand_reoffers',true)='on' \
           AND EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demand_bindings b \
            WHERE b.runtime_id=r.id)) AS assignment",
    )
    .bind::<Text, _>(runtime)
    .get_result::<Holder>(db)
    .await?
    .assignment;
    if let Some(assignment) = holder
        && !held_sent_again(db, runtime).await?
    {
        let now = clock(db).await?;
        if intake::stands(db, &assignment, server, now).await? {
            return Ok(format!("{runtime} {assignment} {now}"));
        }
    }
    Ok(String::new())
}
/// The message process `runtime` holds was sent again by its sender to its
/// Agent (`sent_again`): it is not given back.
async fn held_sent_again(db: &mut AsyncPgConnection, runtime: &str) -> Result<bool> {
    #[derive(QueryableByName)]
    struct Held {
        #[diesel(sql_type = Text)]
        intake_id: String,
    }
    let held = sql_query("SELECT d.intake_id FROM hagency_agent_v1.management_shared_demand_bindings b JOIN hagency_agent_v1.management_shared_demands d ON d.id=b.demand_id WHERE b.runtime_id=$1")
        .bind::<Text, _>(runtime)
        .load::<Held>(db)
        .await?;
    for h in held {
        if sent_again(db, &h.intake_id).await? {
            return Ok(true);
        }
    }
    Ok(false)
}
async fn authorize(
    db: &mut AsyncPgConnection,
    p: &Principal,
    q: &Queued,
    server: &str,
    now: i64,
    fresh: bool,
) -> Result<Work> {
    let w = intake::assignment(db, &q.assignment_id).await?;
    owner(&w, p)?;
    if fresh {
        worker_protocol::require(db, p, now).await?;
    }
    if fresh && !sql_query("SELECT (room_binding_id IS NULL OR EXISTS(SELECT 1 FROM hagency_agent_v1.shared_room_memberships m WHERE m.binding_id=q.room_binding_id AND m.binding_generation=q.room_binding_generation)) AS matched FROM hagency_agent_v1.management_shared_intake q WHERE id=$1").bind::<Text,_>(&q.id).get_result::<Flag>(db).await?.matched {
        return Err(Error::Conflict("shared_room_binding_changed"));
    }
    if fresh
        && (p.device_generation != Some(w.executor_generation)
            || !intake::retainable(db, &q.assignment_id, &w, server, now).await?
            || intake::running_revision(db, &q.assignment_id).await? != q.control_revision)
    {
        return Err(Error::Conflict("shared_demand_authority_changed"));
    }
    Ok(w)
}
/// A first command that has not reported a process is replaced, not
/// succeeded, when it turns out never to have started: its not_started receipt
/// voids it and a new first command is issued. A demand is immutable, so one
/// naming the old command can only end as head_changed, and its event is lost.
/// An event that has no demand yet therefore waits until the first command has
/// started or has been replaced. An existing demand is left to its own course.
async fn awaits_first_start(db: &mut AsyncPgConnection, q: &Queued, h: &Runtime) -> Result<bool> {
    if !is_original_runtime(runtime_version(h)?)
        || !matches!(h.state.as_str(), "pending" | "issued")
        || h.activity_epoch != 0
        || h.process_digest.is_some()
    {
        return Ok(false);
    }
    Ok(!sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demands WHERE intake_id=$1) AS matched")
        .bind::<Text, _>(&q.id)
        .get_result::<Flag>(db)
        .await?
        .matched)
}
/// Time-limit rule 3: while the last process holds a message whose turn has
/// not begun, from a start that said its executor takes messages back, the
/// next message gets no demand yet. If the process ends first, the message
/// is taken back and runs first, in the next process; a demand made now
/// would name a process that is no longer the last one, and could only end
/// (`head_changed`). Once the turn has begun, or the message has ended, the
/// next one is offered. Asked only for an executor that takes messages back
/// while the re-offer is on; an existing demand is left to its own course.
/// Whether the Agent serves, and whether a budget was applied to it, are
/// left to the release, which asks them at the fence: asked here, at the
/// poll, an Agent that serves again by the fence would have its first
/// message given back and run in the next process, and the next message,
/// offered meanwhile behind the process that ended, could only end. The
/// hold lifts once the work begins, or once the fence, a budget, or its
/// message's 24 hours or its period end it (`cancelled`: the first step of
/// its process that could begin it gives up work never begun then,
/// `work::lapse_unbegun`). An Agent with an applied budget is offered
/// nothing here.
async fn holds_unbegun_reoffer(
    db: &mut AsyncPgConnection,
    q: &Queued,
    h: &Runtime,
) -> Result<bool> {
    Ok(sql_query("SELECT NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demands WHERE intake_id=$1) \
        AND EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demand_bindings b \
          JOIN hagency_agent_v1.management_shared_work w ON w.id=b.work_id \
          WHERE b.runtime_id=$2 AND w.state IN('queued','acknowledged') AND w.started_at_ms IS NULL AND w.latest_receipt IS NULL \
            AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_work_refusals x WHERE x.work_id=w.id) \
            AND hagency_agent_v1.shared_start_reoffers(b.demand_id,b.runtime_id)) AS matched")
        .bind::<Text, _>(&q.id)
        .bind::<Text, _>(&h.id)
        .get_result::<Flag>(db)
        .await?
        .matched)
}
async fn ensure(db: &mut AsyncPgConnection, q: &Queued, h: &Runtime) -> Result<Demand> {
    let old =
        sql_query("SELECT * FROM hagency_agent_v1.management_shared_demands WHERE intake_id=$1")
            .bind::<Text, _>(&q.id)
            .get_result::<Demand>(db)
            .await
            .optional()?;
    if let Some(d) = old {
        offer(&d, q)?;
        return Ok(d);
    }
    let id = format!(
        "sdm_{}",
        q.id.strip_prefix("sin_")
            .ok_or(Error::Conflict("shared_intake_changed"))?
    );
    let o = SharedDemandOffer {
        version: 1,
        demand_id: id.clone(),
        assignment_id: q.assignment_id.clone(),
        event_id: q.event_id.clone(),
        event_digest: q.event_digest.clone(),
        control_revision: q.control_revision,
        received_at_ms: q.received_at_ms,
        predecessor_command_id: h.id.clone(),
        predecessor_command_digest: h.digest.clone(),
    };
    o.validate()?;
    sql_query("INSERT INTO hagency_agent_v1.management_shared_demands VALUES($1,$2,$3,$4)")
        .bind::<Text, _>(&id)
        .bind::<Text, _>(&q.id)
        .bind::<Text, _>(wire(&o)?)
        .bind::<Text, _>(allocation_digest(&o)?)
        .execute(db)
        .await?;
    load(db, &id).await
}
async fn refresh(
    db: &mut AsyncPgConnection,
    d: &Demand,
    q: &Queued,
    h: &Runtime,
    now: i64,
) -> Result<()> {
    // A message has one end, its first: one that no longer waits (its time,
    // a Stop, a fence of its reservation, a replaced ledger or the budget's
    // queue ended it) keeps that end, and every end below is written only
    // onto a message that still waits (the database refuses a block of any
    // other).
    if q.state != "pending" || binding(db, &d.id).await?.is_some() {
        return Ok(());
    }
    let o = offer(d, q)?;
    let s = retries::latest_start(db, &d.id).await?;
    let expected = s
        .as_ref()
        .map(|s| s.runtime_id.as_str())
        .unwrap_or(&o.predecessor_command_id);
    if h.id != expected {
        return block(db, d, q, "head_changed", "\"head_changed\"").await;
    }
    let Some(s) = s else { return Ok(()) };
    if h.state != "stopped" {
        return Ok(());
    }
    // The message waits for its executor: for the start of a retry it asked
    // for; for an executor that takes messages back (time-limit rule 3),
    // whether or not the attempt had reported a process, for its evidence
    // that the process stopped, with which it may ask for the event to be
    // retried; and for an attempt that never reported a process, stopped by
    // the time bound, for the executor's evidence: not_started may still
    // retry its event, and only the executor can prove it (ADR-193
    // amendment). It is one wait, bounded once per message, so that a
    // message never waits for an executor that does not come back
    // (`timeouts::STOPPED_WAIT_MS`).
    let waits = retries::offered(db, &d.id).await?.is_some()
        || if s.reoffers {
            timeouts::awaiting_evidence(db, h).await?
        } else {
            h.process_digest.is_none()
                && h.activity_epoch == 0
                && attempts::latest_evidence(db, &h.id, None).await?.is_none()
        };
    if waits {
        if timeouts::wait_over(db, &d.id, now).await? {
            return end_wait(db, d, q).await;
        }
        return Ok(());
    }
    // Evidence that came without a request to retry ends the event: the
    // process had reported, or its executor proved the stop and did not ask
    // for the retry (`retry_not_requested`).
    block(db, d, q, "head_changed", "\"retry_not_requested\"").await
}
/// End a message whose wait for its executor is over. No turn of it began:
/// it is not bound to a process, the one it was started for stopped, and
/// work of it that a process gave back had not begun there. Its cause names
/// the case refresh waited in: a message whose latest start said that its
/// executor takes messages back ends by its wait (`retry_lapsed`), given
/// back or not; any other waited for the evidence of an attempt that never
/// reported a process, or for a retry asked for with it, and ends as never
/// started (`never_started`). Either way its sender may send it again. Once
/// a budget was applied to its Agent, it ends as every message the earlier
/// protocol had started when the budget was applied (`budget_applied`, see
/// block), which its status has read since then and the budget's queue
/// records as it moves on.
async fn end_wait(db: &mut AsyncPgConnection, d: &Demand, q: &Queued) -> Result<()> {
    let reoffers = retries::latest_start(db, &d.id)
        .await?
        .is_some_and(|s| s.reoffers);
    let cause = if reoffers {
        "\"retry_lapsed\""
    } else {
        "\"never_started\""
    };
    block(db, d, q, "head_changed", cause).await
}
/// What the next poll would record for demand `id`, once its wait for its
/// executor is over (`timeouts::wait_over`, checked again in refresh in
/// this transaction): the ends of its intake first, as the poll applies
/// them (its time limits, and the end that a budget applied since it was
/// started gives it), then its end. The queue then moves on.
pub(super) async fn lapse(db: &mut AsyncPgConnection, id: &str, now: i64) -> Result<()> {
    let d = load(db, id).await?;
    let q = queued(db, &d.intake_id).await?;
    intake::expire(db, &q.assignment_id, now).await?;
    let q = queued(db, &d.intake_id).await?;
    let Some(h) = head(db, &q.assignment_id).await? else {
        return Ok(());
    };
    refresh(db, &d, &q, &h, now).await
}
/// The time bound stopped `runtime` without a work binding. If it reported a
/// process, end the demand that started it now (as a later poll would), unless
/// that start said its executor takes messages back: such a demand waits for
/// the executor's evidence, a bounded time (see refresh). A v2 attempt that
/// never reported a process keeps its demand for the executor's evidence, a
/// bounded time too: only that evidence may retry the event. A budget demand
/// has no retry and ends now. Only a still-current, unbound, unblocked demand
/// changes.
///
/// The ends a poll would record now are recorded first, as a stop records
/// them, so that a message whose end the chat status already reads (its 24
/// hours or its period over, its room binding gone) keeps that end: only
/// one that still waits is ended here. They are recorded under a savepoint
/// of their own: whatever keeps them from being recorded (a database
/// failure) is rolled back alone, with a warning, and the time bound still
/// stops the process and ends what still waits. An Agent whose calendar
/// cannot be read is read as one without periods. In the budget's queue,
/// where those ends leave a message blocked on allowance as it is, the end
/// the chat status works out for it is kept (`budget::worked_out_end`).
pub(super) async fn interrupt(db: &mut AsyncPgConnection, runtime: &str) -> Result<()> {
    let recorded = crate::database::savepoint(db, async |db: &mut AsyncPgConnection| {
        let now = clock(db).await?;
        let a = sql_query("SELECT assignment_id AS id FROM hagency_agent_v1.management_shared_runtimes WHERE id=$1")
            .bind::<Text, _>(runtime)
            .get_result::<Id>(db)
            .await?;
        intake::expire(db, &a.id, now).await.map(|_| ())
    })
    .await;
    if let Err(error) = recorded {
        tracing::warn!(
            runtime_id = %runtime,
            code = %error,
            "The time bound ends a message before the ends a poll would record were recorded"
        );
    }
    let v2 = sql_query("SELECT s.demand_id AS id FROM (SELECT demand_id,runtime_id FROM hagency_agent_v1.management_shared_demand_starts UNION ALL SELECT demand_id,runtime_id FROM hagency_agent_v1.management_shared_demand_retry_starts) s JOIN hagency_agent_v1.management_shared_demands d ON d.id=s.demand_id JOIN hagency_agent_v1.management_shared_intake q ON q.id=d.intake_id JOIN hagency_agent_v1.management_shared_runtimes r ON r.id=s.runtime_id WHERE s.runtime_id=$1 AND (r.process_digest IS NOT NULL OR r.activity_epoch>0) AND NOT hagency_agent_v1.shared_start_reoffers(s.demand_id,s.runtime_id) AND q.state='pending' AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demand_bindings b WHERE b.demand_id=d.id) AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demand_blocks k WHERE k.demand_id=d.id) AND EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_controls c WHERE c.assignment_id=q.assignment_id AND c.mode='running' AND c.revision=q.control_revision)")
        .bind::<Text, _>(runtime)
        .get_result::<Id>(db)
        .await
        .optional()?;
    if let Some(id) = v2 {
        let d = load(db, &id.id).await?;
        let q = queued(db, &d.intake_id).await?;
        block(db, &d, &q, "head_changed", "\"time_bound_stopped\"").await?;
    }
    let v3 = sql_query("SELECT s.demand_id AS id FROM hagency_agent_v1.management_shared_budget_demand_starts s WHERE s.runtime_id=$1 AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_budget_demand_bindings b WHERE b.demand_id=s.demand_id) AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_budget_demand_terminals t WHERE t.demand_id=s.demand_id)")
        .bind::<Text, _>(runtime)
        .get_result::<Id>(db)
        .await
        .optional()?;
    if let Some(id) = v3 {
        let d = load(db, &id.id).await?;
        // A message blocked on allowance keeps its intake as it is through
        // the ends recorded above, and so does one whose ends could not be
        // recorded: the end the chat status works out for it is kept here.
        // Its 24 hours or its period over is recorded as the budget poll
        // records it (`expired`). Its room binding gone, its Agent stopped or
        // its reservation fenced, it has ended already, and nothing offers
        // it again. Only one that still waits ends here (`head_changed`).
        let now = clock(db).await?;
        match budget::worked_out_end(db, &d.intake_id, now)
            .await?
            .as_deref()
        {
            None => budget::terminal(db, &d, "head_changed").await?,
            Some("event_expired") => budget::terminal(db, &d, "expired").await?,
            Some(_) => {}
        }
    }
    Ok(())
}
// Restriction remains effective when the feature is disabled; old linked
// processes/work cannot fall back to legacy authority after Stop or rearming.
pub(super) async fn current(db: &mut AsyncPgConnection, r: &Runtime, now: i64) -> Result<bool> {
    if !budget::current(db, r, now).await? {
        return Ok(false);
    }
    Ok(sql_query("SELECT NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demands d JOIN hagency_agent_v1.management_shared_intake q ON q.id=d.intake_id JOIN hagency_agent_v1.management_shared_controls c ON c.assignment_id=q.assignment_id WHERE (EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demand_starts s WHERE s.demand_id=d.id AND s.runtime_id=$1) OR EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demand_retry_starts s WHERE s.demand_id=d.id AND s.runtime_id=$1) OR EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demand_bindings b WHERE b.demand_id=d.id AND b.runtime_id=$1)) AND (c.mode<>'running' OR c.revision<>q.control_revision OR q.state NOT IN('pending','bound') OR (q.state='pending' AND q.expires_at_ms<=$2) OR EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demand_blocks k WHERE k.demand_id=d.id))) AS matched").bind::<Text,_>(&r.id).bind::<BigInt,_>(now).get_result::<Flag>(db).await?.matched)
}
pub(super) async fn allowed(
    db: &mut AsyncPgConnection,
    policy: &ManagementPolicy,
    r: &Runtime,
) -> Result<bool> {
    if policy.shared_demands() && policy.shared_durable_intake() {
        return Ok(true);
    }
    if budget::linked(db, &r.id).await? {
        return Ok(false);
    }
    Ok(!sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demand_starts WHERE runtime_id=$1 UNION ALL SELECT 1 FROM hagency_agent_v1.management_shared_demand_retry_starts WHERE runtime_id=$1 UNION ALL SELECT 1 FROM hagency_agent_v1.management_shared_demand_bindings WHERE runtime_id=$1) AS matched").bind::<Text,_>(&r.id).get_result::<Flag>(db).await?.matched)
}
/// Only a committed, authenticated discovery transaction counts. The declaration
/// still owns protocol freshness. Sample the two lanes independently, at most
/// once per ten seconds per lane, without locking the row during the scan.
async fn record_discovery(db: &mut AsyncPgConnection, p: &Principal, budget: bool) -> Result<()> {
    let (device, generation) = device(p)?;
    sql_query("WITH sample AS (SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint AS now)
        UPDATE hagency_agent_v1.management_shared_executor_protocols AS s SET
          ordinary_poll_at_ms=CASE WHEN $5 THEN s.ordinary_poll_at_ms ELSE sample.now END,
          budget_poll_at_ms=CASE WHEN $5 THEN sample.now ELSE s.budget_poll_at_ms END
        FROM sample WHERE s.device_id=$1 AND s.generation=$2 AND s.session_id=$3 AND s.owner_user_id=$4 AND s.qualified
          AND coalesce(CASE WHEN $5 THEN s.budget_poll_at_ms ELSE s.ordinary_poll_at_ms END,0)<=sample.now-10000")
        .bind::<Text,_>(device).bind::<BigInt,_>(generation).bind::<Text,_>(&p.session_id)
        .bind::<Text,_>(&p.user_id).bind::<Bool,_>(budget).execute(db).await?;
    Ok(())
}

impl DomainStore {
    pub async fn poll_shared_demand(
        &self,
        p: &Principal,
        policy: &ManagementPolicy,
        input: SharedDemandPollInput,
    ) -> Result<SharedDemandPoll> {
        self.poll_shared_demand_inner(p, policy, input, false, false, false)
            .await
    }
    pub async fn poll_shared_demand_v4(
        &self,
        p: &Principal,
        policy: &ManagementPolicy,
        input: SharedDemandPollInput,
    ) -> Result<SharedDemandPoll> {
        self.poll_shared_demand_inner(p, policy, input, true, false, false)
            .await
    }
    pub async fn poll_shared_demand_v5(
        &self,
        p: &Principal,
        policy: &ManagementPolicy,
        input: SharedDemandPollInput,
    ) -> Result<SharedDemandPoll> {
        self.poll_shared_demand_inner(p, policy, input, true, true, false)
            .await
    }
    pub async fn poll_shared_demand_v6(
        &self,
        p: &Principal,
        policy: &ManagementPolicy,
        input: SharedDemandPollInput,
    ) -> Result<SharedDemandPoll> {
        self.poll_shared_demand_inner(p, policy, input, true, true, true)
            .await
    }
    async fn poll_shared_demand_inner(
        &self,
        p: &Principal,
        policy: &ManagementPolicy,
        input: SharedDemandPollInput,
        allow_claude: bool,
        allow_octos: bool,
        allow_antigravity: bool,
    ) -> Result<SharedDemandPoll> {
        enabled_demand(policy)?;
        if let Some(a) = &input.after {
            key(a)?;
        }
        self.db.write_transaction(async|db:&mut AsyncPgConnection|{
 Self::authorize(db,p,0).await?;let (device,generation)=device(p)?;let now=clock(db).await?;
 let ids=sql_query("SELECT a.id FROM hagency_agent_v1.management_shared_assignments a JOIN hagency_agent_v1.management_shared_controls c ON c.assignment_id=a.id WHERE a.executor_owner_user_id=$1 AND a.executor_device_id=$2 AND a.executor_generation=$3 AND NOT hagency_agent_v1.executor_ledger_replaced_request(a.request_id) AND c.mode='running' AND EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_runtimes root WHERE root.assignment_id=a.id AND NOT root.issuance_void AND (root.payload::jsonb->>'version'='1' OR ($5 AND root.payload::jsonb->>'version'='4') OR ($6 AND root.payload::jsonb->>'version'='5') OR ($7 AND root.payload::jsonb->>'version'='6'))) AND EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_intake q WHERE q.assignment_id=a.id AND q.control_revision=c.revision AND q.state='pending') ORDER BY (a.id<=$4),a.id LIMIT 16").bind::<Text,_>(&p.user_id).bind::<Text,_>(device).bind::<BigInt,_>(generation).bind::<Text,_>(input.after.as_deref().unwrap_or("")).bind::<Bool,_>(allow_claude).bind::<Bool,_>(allow_octos).bind::<Bool,_>(allow_antigravity).load::<Id>(db).await?;
 let mut found=None;let mut after=None;for id in ids {after=Some(id.id.clone());
 // An Agent whose calendar cannot be read is passed over, with a warning
 // (`intake::readable_period_start`): its messages are given every end
 // but that of their period, and the other Agents are still offered.
 if intake::expire(db,&id.id,now).await?.is_none(){continue;}let revision=intake::running_revision(db,&id.id).await?;let Some(q)=oldest(db,&id.id,revision).await? else{continue};let w=match authorize(db,p,&q,&self.server,now,true).await {Ok(w)=>w,Err(Error::Conflict(_)|Error::NotFound(_))=>continue,Err(e)=>return Err(e)};
 // So is one whose calendar is read, but whose pool grant no longer reads
 // its period (the rules of its zone changed): its start would be refused.
 if !intake::steps_validate(&id.id,&w,&self.server)?{continue;}let Some(h)=head(db,&id.id).await? else{continue};if runtime_version(&h)?==3 || has_applied_budget(db,&w.request_id).await? || awaits_first_start(db,&q,&h).await? || (policy.shared_demand_reoffers() && input.reoffers && holds_unbegun_reoffer(db,&q,&h).await?) {continue;}let d=ensure(db,&q,&h).await?;refresh(db,&d,&q,&h,now).await?;if status(db,&d).await?.state!="offered" && started(db,&d.id).await?.is_none(){continue}let c:ManagedAgentReserveCommand=decode(&w.payload)?;if known(db,&id.id).await?>=c.requested_tokens && started(db,&d.id).await?.is_none(){block(db,&d,&q,"budget_blocked",r#"{"reason":"budget_blocked","source":"known_consumption_exhausted"}"#).await?;}let value=visible(db,&d,input.retries,input.reoffers).await?;if matches!(value.state.as_str(),"offered"|"start_committed"|"retry_offered"){found=Some(value);break}}
 record_discovery(db,p,false).await?;
 Ok(SharedDemandPoll{demand:found,next_after:after})
 }).await
    }
    pub async fn recover_shared_demand(
        &self,
        p: &Principal,
        id: &str,
        input: SharedDemandRecoverInput,
    ) -> Result<SharedDemandStatus> {
        key(id)?;
        self.db
            .write_transaction(async |db: &mut AsyncPgConnection| {
                Self::authorize(db, p, 0).await?;
                let d = load(db, id).await?;
                let q = queued(db, &d.intake_id).await?;
                let now = clock(db).await?;
                authorize(db, p, &q, &self.server, now, false).await?;
                if d.digest != input.demand_digest {
                    return Err(Error::Conflict("shared_demand_changed"));
                }
                intake::expire(db, &q.assignment_id, now).await?;
                visible(db, &d, input.retries, input.reoffers).await
            })
            .await
    }
    pub async fn shared_demand_work_binding(
        &self,
        p: &Principal,
        id: &str,
        input: SharedDemandWorkInput,
    ) -> Result<Option<SharedDemandWorkBinding>> {
        key(id)?;
        self.db.read_transaction(async|db:&mut AsyncPgConnection|{Self::authorize_identity(db,p,0).await?;let row=sql_query("SELECT w.runtime_id,w.payload,w.digest FROM hagency_agent_v1.management_shared_work w WHERE w.id=$1").bind::<Text,_>(id).get_result::<Started>(db).await.map_err(hidden)?;let r=runtime(db,&row.runtime_id).await?;owner(&original(db,&r).await?,p)?;WorkProtocol::Assignment.check(&r)?;if row.digest!=input.work_digest||r.digest!=input.runtime_command_digest{return Err(Error::Conflict("shared_work_changed"));}let did=sql_query("SELECT demand_id AS id FROM hagency_agent_v1.management_shared_demand_bindings WHERE work_id=$1").bind::<Text,_>(id).get_result::<Id>(db).await.optional()?;let Some(did)=did else{return Ok(None)};let d=load(db,&did.id).await?;let q=queued(db,&d.intake_id).await?;Ok(Some(SharedDemandWorkBinding{offer:offer(&d,&q)?,demand_digest:d.digest.clone(),binding:binding(db,&d.id).await?.ok_or(Error::Conflict("shared_binding_missing"))?}))}).await
    }
}
/// Called in the existing live work-poll transaction, after current Matrix
/// observation. Only one work item can ever be attached to a one-turn process.
pub(super) async fn promote(
    db: &mut AsyncPgConnection,
    p: &Principal,
    policy: &ManagementPolicy,
    r: &Runtime,
    server: &str,
    now: i64,
) -> Result<()> {
    if !policy.shared_demands() || !policy.shared_durable_intake() {
        return Ok(());
    }
    enabled_demand(policy)?;
    let revision = intake::running_revision(db, &r.assignment_id).await?;
    // Nothing is offered for an Agent whose calendar cannot be read. (The
    // work poll that calls this has refused such an Agent's process before
    // here wherever its command carries the calendar, as every one with
    // recurring terms does: `invalid_resource_grant_calendar`.)
    if intake::expire(db, &r.assignment_id, now).await?.is_none() {
        return Ok(());
    }
    let Some(q) = oldest(db, &r.assignment_id, revision).await? else {
        return Ok(());
    };
    let w = authorize(db, p, &q, server, now, true).await?;
    if runtime_version(r)? == 3 || has_applied_budget(db, &w.request_id).await? {
        return Ok(());
    }
    if head(db, &r.assignment_id)
        .await?
        .is_none_or(|h| h.id != r.id)
    {
        return Err(Error::Conflict("shared_attempt_head_changed"));
    }
    let used=sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_work WHERE runtime_id=$1) AS matched").bind::<Text,_>(&r.id).get_result::<Flag>(db).await?.matched;
    if used {
        return Ok(());
    }
    let d = ensure(db, &q, r).await?;
    refresh(db, &d, &q, r, now).await?;
    let s = status(db, &d).await?;
    if !matches!(s.state.as_str(), "offered" | "start_committed") {
        return Ok(());
    }
    let c: ManagedAgentReserveCommand = decode(&w.payload)?;
    if known(db, &r.assignment_id).await? >= c.requested_tokens {
        block(
            db,
            &d,
            &q,
            "budget_blocked",
            r#"{"reason":"budget_blocked","source":"known_consumption_exhausted"}"#,
        )
        .await?;
        return Ok(());
    }
    let event: RetainedEvent = decode(&q.event_payload)?;
    let m = membership_for(db, r, &event.room_id).await?;
    if allocation_digest(&event)? != q.event_digest
        || event.event_id != q.event_id
        || event.room_id != m.room_id
        || !m.addressed_by(&event.sender_mxid, &event.mentioned_mxids, false)
        || event.is_edit
    {
        return Err(Error::Conflict("shared_event_changed"));
    }
    let v = SharedWorkItem {
        room_binding: room_binding(&m, &r.assignment_id),
        encrypted: event.encrypted,
        id: format!("swork_{}", entity_id()?),
        assignment_id: r.assignment_id.clone(),
        runtime_command_digest: r.digest.clone(),
        event_id: event.event_id.clone(),
        room_id: event.room_id,
        requester_mxid: event.sender_mxid,
        thread_root: event.thread_root.unwrap_or(event.event_id),
        body_digest: hash(&event.body),
        body: event.body,
        execution_id: format!("sx_{}", entity_id()?),
        created_at_ms: q.received_at_ms,
    };
    v.validate()?;
    let digest = allocation_digest(&v)?;
    sql_query("INSERT INTO hagency_agent_v1.management_shared_work(id,runtime_id,event_id,payload,digest,created_at_ms) VALUES($1,$2,$3,$4,$5,$6)").bind::<Text,_>(&v.id).bind::<Text,_>(&r.id).bind::<Text,_>(&v.event_id).bind::<Text,_>(wire(&v)?).bind::<Text,_>(&digest).bind::<BigInt,_>(v.created_at_ms).execute(db).await?;
    work::context::register_mode(db, policy, &v.id).await?;
    let b = SharedDemandBinding {
        version: 1,
        demand_id: d.id.clone(),
        demand_digest: d.digest.clone(),
        control_revision: q.control_revision,
        assignment_id: q.assignment_id,
        event_id: q.event_id,
        received_at_ms: q.received_at_ms,
        runtime_command_id: r.id.clone(),
        runtime_command_digest: r.digest.clone(),
        work_id: v.id.clone(),
        work_digest: digest,
    };
    sql_query(
        "INSERT INTO hagency_agent_v1.management_shared_demand_bindings VALUES($1,$2,$3,$4,$5)",
    )
    .bind::<Text, _>(&d.id)
    .bind::<Text, _>(&v.id)
    .bind::<Text, _>(&r.id)
    .bind::<Text, _>(wire(&b)?)
    .bind::<Text, _>(allocation_digest(&b)?)
    .execute(db)
    .await?;
    sql_query("UPDATE hagency_agent_v1.management_shared_intake SET state='bound',reason=NULL WHERE id=$1").bind::<Text,_>(&q.id).execute(db).await?;
    Ok(())
}

/// Why a start of `d`'s event would be refused now, if it would be: a budget
/// was applied to the Agent (its messages then run under the budget
/// protocol), or the event is no longer the next waiting one of the current
/// period, or it was given back, or has a retry offered, and was sent again
/// (`sent_again`; its next read ends it). A retry is opened only where its
/// start would be accepted.
async fn start_refusal(
    db: &mut AsyncPgConnection,
    d: &Demand,
    q: &Queued,
    w: &Work,
    now: i64,
) -> Result<Option<&'static str>> {
    if has_applied_budget(db, &w.request_id).await? {
        return Ok(Some("shared_budget_execution_required"));
    }
    // A message whose wait for its executor is over gets no new attempt
    // (`timeouts::STOPPED_WAIT_MS`): it ends at the next read or sweep.
    if q.state != "pending"
        || q.expires_at_ms <= now
        || oldest(db, &q.assignment_id, q.control_revision)
            .await?
            .is_none_or(|v| v.id != q.id)
        || binding(db, &d.id).await?.is_some()
        || timeouts::wait_over(db, &d.id, now).await?
        || (released(db, &d.id).await? || retries::offered(db, &d.id).await?.is_some())
            && sent_again(db, &d.intake_id).await?
    {
        return Ok(Some("shared_demand_not_current"));
    }
    Ok(None)
}
/// Whether a budget change was applied to the Agent of request `id`. Applied
/// results are permanent (migration 2026-11-19-000122).
pub(super) async fn has_applied_budget(db: &mut AsyncPgConnection, id: &str) -> Result<bool> {
    Ok(sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.management_agent_budget_commands c JOIN hagency_agent_v1.management_agent_budget_results r ON r.command_id=c.id WHERE c.request_id=$1 AND r.state='applied') AS matched").bind::<Text,_>(id).get_result::<Flag>(db).await?.matched)
}
