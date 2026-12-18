//! Budget reassessment appends to an original offer; it never rebases its head or event.
use super::*;
use crate::management_shared_budget_types::*;
#[path = "management_shared_budget_demand_start.rs"]
mod start;

#[derive(QueryableByName)]
struct Pin {
    #[diesel(sql_type=Text)]
    payload: String,
    #[diesel(sql_type=Text)]
    digest: String,
}
#[derive(QueryableByName)]
struct Block {
    #[diesel(sql_type=Text)]
    reason: String,
    #[diesel(sql_type=Text)]
    payload: String,
    #[diesel(sql_type=Text)]
    digest: String,
}
fn original_block_evidence(b: Block) -> Result<SharedOriginalBudgetBlock> {
    // The retained v2 row hashes its exact serialized bytes. V3's public proof
    // uses the canonical DTO digest shared with native. Verify the old bytes
    // before deriving that proof; never rewrite the original block or digest.
    if hash(&b.payload) != b.digest {
        return Err(Error::Conflict("shared_demand_block_changed"));
    }
    let value: serde_json::Value = serde_json::from_str(&b.payload)
        .map_err(|_| Error::Conflict("shared_demand_block_changed"))?;
    // Legacy automatic exhaustion stored this exact JSON string. Its raw hash
    // still authenticates the evidence; do not reinterpret other scalar blocks.
    let legacy = b.reason == "budget_blocked" && value == "known_consumption_exhausted";
    if value["reason"] != b.reason && !legacy {
        return Err(Error::Conflict("shared_demand_block_changed"));
    }
    Ok(SharedOriginalBudgetBlock {
        reason: b.reason,
        payload_digest: allocation_digest(&value)?,
    })
}
fn enabled_budget(p: &ManagementPolicy) -> Result<()> {
    enabled_demand(p)?;
    budget_attempts::fresh_enabled(p)
}
async fn original_block(
    db: &mut AsyncPgConnection,
    id: &str,
) -> Result<Option<SharedOriginalBudgetBlock>> {
    sql_query("SELECT reason,payload,digest FROM hagency_agent_v1.management_shared_demand_blocks WHERE demand_id=$1")
        .bind::<Text,_>(id).get_result::<Block>(db).await.optional()?
        .map(original_block_evidence).transpose()
}
/// A v2 block other than on allowance: v3 never takes such a message up (its
/// records refuse it, `validate_shared_budget_demand`).
async fn ended_in_v2(db: &mut AsyncPgConnection, id: &str) -> Result<bool> {
    Ok(sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demand_blocks WHERE demand_id=$1 AND reason<>'budget_blocked') AS matched")
        .bind::<Text,_>(id).get_result::<Flag>(db).await?.matched)
}
/// A block on usage in this queue, under any budget revision. It ends the
/// message at once, as a block on usage does without a budget: a new budget
/// counts the same calls.
async fn blocked_on_usage(db: &mut AsyncPgConnection, id: &str) -> Result<bool> {
    Ok(sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_budget_demand_blocks WHERE demand_id=$1 AND reason='usage_unrepresentable') AS matched")
        .bind::<Text,_>(id).get_result::<Flag>(db).await?.matched)
}
async fn started(db: &mut AsyncPgConnection, id: &str) -> Result<Option<Started>> {
    Ok(sql_query("SELECT runtime_id,payload,digest FROM hagency_agent_v1.management_shared_budget_demand_starts WHERE demand_id=$1")
        .bind::<Text,_>(id).get_result(db).await.optional()?)
}
pub(in super::super) async fn binding(
    db: &mut AsyncPgConnection,
    id: &str,
) -> Result<Option<SharedDemandBinding>> {
    let Some(row)=sql_query("SELECT runtime_id,payload,digest FROM hagency_agent_v1.management_shared_budget_demand_bindings WHERE demand_id=$1")
        .bind::<Text,_>(id).get_result::<Started>(db).await.optional()? else{return Ok(None)};
    let v: SharedDemandBinding = decode(&row.payload)?;
    if v.demand_id != id
        || v.runtime_command_id != row.runtime_id
        || allocation_digest(&v)? != row.digest
    {
        return Err(Error::Conflict("shared_binding_changed"));
    }
    Ok(Some(v))
}
async fn latest_pin(db: &mut AsyncPgConnection, id: &str) -> Result<SharedExecutionBudget> {
    let p=sql_query("SELECT payload,digest FROM hagency_agent_v1.management_shared_budget_demand_heads WHERE demand_id=$1 ORDER BY budget_revision DESC LIMIT 1")
        .bind::<Text,_>(id).get_result::<Pin>(db).await.map_err(hidden)?;
    let pin: SharedExecutionBudget = decode(&p.payload)?;
    pin.validate()?;
    if allocation_digest(&pin)? != p.digest {
        return Err(Error::Conflict("shared_budget_head_changed"));
    }
    Ok(pin)
}
async fn save_pin(
    db: &mut AsyncPgConnection,
    d: &Demand,
    pin: &SharedExecutionBudget,
) -> Result<()> {
    let p = wire(pin)?;
    let digest = allocation_digest(pin)?;
    sql_query("INSERT INTO hagency_agent_v1.management_shared_budget_demand_heads VALUES($1,$2,$3,$4,$5) ON CONFLICT(demand_id,budget_revision) DO NOTHING")
        .bind::<Text,_>(&d.id).bind::<BigInt,_>(pin.budget_revision).bind::<Text,_>(&pin.budget_digest).bind::<Text,_>(&p).bind::<Text,_>(&digest).execute(db).await?;
    if latest_pin(db, &d.id).await? != *pin {
        return Err(Error::Conflict("shared_budget_head_changed"));
    }
    Ok(())
}
/// Ends a message in this queue. A message has one end, its first: this
/// records one only for a message that has not ended (one that waits, or
/// waits for allowance), or that v2 ended, which the queue then moves past
/// (its end stays v2's). The end is recorded on the message's intake as
/// well, as every other end is, so that a later stop, the end of its time,
/// a fence or a replaced ledger, each of which changes only a message that
/// still waits, leaves it as it is.
pub(super) async fn terminal(db: &mut AsyncPgConnection, d: &Demand, reason: &str) -> Result<()> {
    let payload = wire(&json!({"demandDigest":d.digest,"reason":reason}))?;
    sql_query("INSERT INTO hagency_agent_v1.management_shared_budget_demand_terminals SELECT d.id,$2,$3,$4 FROM hagency_agent_v1.management_shared_demands d JOIN hagency_agent_v1.management_shared_intake q ON q.id=d.intake_id WHERE d.id=$1 AND (q.state='pending' OR (q.state='blocked' AND (q.reason='budget_blocked' OR EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demand_blocks b WHERE b.demand_id=d.id AND b.reason<>'budget_blocked')))) ON CONFLICT(demand_id) DO NOTHING")
        .bind::<Text,_>(&d.id).bind::<Text,_>(reason).bind::<Text,_>(&payload).bind::<Text,_>(hash(&payload)).execute(db).await?;
    let waited = queued(db, &d.intake_id).await?.state == "pending";
    intake::record_budget_end(db, &d.intake_id).await?;
    // A message given back to the queue (migration 2026-12-01-000169) that
    // this end is the first end of is reported as a block of it would be:
    // v2 had started it, and a budget was applied (`budget_applied`).
    if waited
        && reason == "head_changed"
        && queued(db, &d.intake_id).await?.state != "pending"
        && super::released(db, &d.id).await?
    {
        super::note_end(&d.id, Some("budget_applied".into()));
    }
    Ok(())
}
/// The end the chat status works out, in its order, for the message of
/// intake `id` that no record has ended yet, other than the end an applied
/// budget gives (`head_changed`): its room binding gone
/// (`room_authority_changed`), its 24 hours or its period over
/// (`event_expired`), its Agent stopped (`explicit_stop`), its reservation
/// fenced for good (`assignment_authority_changed`). `None` when none holds.
/// An Agent whose calendar cannot be read is read as one without periods, as
/// the chat status reads it.
pub(super) async fn worked_out_end(
    db: &mut AsyncPgConnection,
    id: &str,
    now: i64,
) -> Result<Option<String>> {
    #[derive(QueryableByName)]
    struct End {
        #[diesel(sql_type = diesel::sql_types::Nullable<Text>)]
        reason: Option<String>,
    }
    let q = queued(db, id).await?;
    let start = intake::readable_period_start(db, &q.assignment_id, now)
        .await?
        .unwrap_or(0);
    Ok(sql_query("SELECT CASE \
        WHEN q.room_binding_id IS NOT NULL AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.shared_room_memberships m WHERE m.binding_id=q.room_binding_id AND m.binding_generation=q.room_binding_generation) THEN 'room_authority_changed' \
        WHEN q.expires_at_ms<=$2 OR q.received_at_ms<$3 THEN 'event_expired' \
        WHEN control.mode IS DISTINCT FROM 'running' OR control.revision<>q.control_revision THEN 'explicit_stop' \
        WHEN a.state='fenced' THEN 'assignment_authority_changed' END AS reason \
        FROM hagency_agent_v1.management_shared_intake q \
        JOIN hagency_agent_v1.management_shared_assignments a ON a.id=q.assignment_id \
        LEFT JOIN hagency_agent_v1.management_shared_controls control ON control.assignment_id=a.id \
        WHERE q.id=$1")
        .bind::<Text, _>(id)
        .bind::<BigInt, _>(now)
        .bind::<BigInt, _>(start)
        .get_result::<End>(db)
        .await?
        .reason)
}

pub(in super::super) const RETIRED_STARTS: &str = "SELECT d.* FROM hagency_agent_v1.management_shared_intake q \
        JOIN hagency_agent_v1.management_shared_demands d ON d.intake_id=q.id \
        JOIN hagency_agent_v1.management_shared_assignments a ON a.id=q.assignment_id \
        JOIN hagency_agent_v1.management_shared_controls c ON c.assignment_id=a.id \
        WHERE q.assignment_id=$1 AND (q.state='pending' OR (q.state='blocked' AND q.reason='budget_blocked')) \
          AND (q.room_binding_id IS NULL OR EXISTS(SELECT 1 FROM hagency_agent_v1.shared_room_memberships m \
            WHERE m.binding_id=q.room_binding_id AND m.binding_generation=q.room_binding_generation)) \
          AND q.expires_at_ms>$2 AND q.received_at_ms>=$3 \
          AND c.mode='running' AND c.revision=q.control_revision AND a.state<>'fenced' \
          AND EXISTS(SELECT 1 FROM hagency_agent_v1.management_agent_budget_commands bc \
            JOIN hagency_agent_v1.management_agent_budget_results br ON br.command_id=bc.id \
            WHERE bc.request_id=a.request_id AND br.state='applied') \
          AND EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demand_starts s WHERE s.demand_id=d.id) \
          AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_event_pins p \
            JOIN hagency_agent_v1.management_shared_work w ON w.id=p.work_id \
            WHERE p.assignment_id=q.assignment_id AND p.event_id=q.event_id) \
          AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_budget_demand_terminals t WHERE t.demand_id=d.id) \
        ORDER BY q.received_at_ms,q.id";

/// Ends, as the budget poll ends them (`head_changed`), the messages of
/// assignment `id` that v2 started and no work was given for, now that a
/// budget applied to their Agent has retired v2: the end the chat status
/// works out for them before the poll comes (read with the `endReason`
/// `budget_applied`), one given back to the queue included, whose end is
/// then logged as the poll logs it (`terminal`). Only where the status reads
/// that end: none of the ends it reads first holds (its room binding gone,
/// its 24 hours or its period over, from `period_start` on; its Agent
/// stopped; its reservation fenced for good), and it still waits, or waits
/// for allowance. `intake::expire` calls it after recording those ends.
pub(in super::super) async fn end_retired_starts(
    db: &mut AsyncPgConnection,
    id: &str,
    now: i64,
    period_start: i64,
) -> Result<()> {
    let retired = sql_query(RETIRED_STARTS)
        .bind::<Text, _>(id)
        .bind::<BigInt, _>(now)
        .bind::<BigInt, _>(period_start)
        .load::<Demand>(db)
        .await?;
    for d in &retired {
        terminal(db, d, "head_changed").await?;
    }
    Ok(())
}
/// Whether a message this queue started, and whose process has stopped, has
/// an end that only the chat status works out. Blocked on allowance when the
/// queue started it, such a message keeps its intake as it is; the time
/// bound recorded no end for it, so as to keep the one the status reads
/// (its room binding gone, its Agent stopped, its reservation fenced, and
/// its time over since), and nothing records one later. Its computer reads
/// it as ended (`head_changed`, in `status`), or it would send its start
/// again for good; nothing is recorded, so the chat status keeps its end.
/// Only once its process has stopped: until then the time bound may still
/// record an end of its own, and a computer keeps the first end it reads.
async fn ended_unrecorded(
    db: &mut AsyncPgConnection,
    d: &Demand,
    q: &Queued,
    s: &Started,
) -> Result<bool> {
    if q.state != "blocked" || runtime(db, &s.runtime_id).await?.state != "stopped" {
        return Ok(false);
    }
    let now = clock(db).await?;
    Ok(worked_out_end(db, &d.intake_id, now).await?.is_some())
}
/// Whether a message that v2 blocked on allowance, and that no start, block
/// or record of this queue has taken or ended, has an end the status works
/// out (`worked_out_end`): its room binding gone, its 24 hours or its period
/// over, its Agent stopped, its reservation fenced. The queue no longer
/// offers such a message, and records no end for it but `expired` (its 24
/// hours over, while it is still the first), so its computer reads it as
/// ended (`expired`, in `status`), or a start the computer saved for it
/// would hold the Agent's place for good. It reads `expired` whatever the
/// end: the end the status works out can change (a stop first, its time over
/// since), a computer keeps the first end it reads, and the only end
/// recorded later for such a message is `expired`. Never `cancelled`, which
/// a computer before Hagency Desktop #304 reads as its owner's stop. Nothing
/// is recorded, so the chat status keeps its own end. The code reads any
/// message that v2 blocked, but one this queue blocked on usage (given
/// `head_changed` by this queue's poll); only one blocked on allowance
/// reaches it, as a message that v2 blocked otherwise has no pin of this
/// queue (its records refuse one, `validate_shared_budget_demand`), and
/// `status` reads nothing without it. Nothing records an end on the intake
/// of such a message. One that v2 left waiting is not read so: the next v2
/// poll or a stop records its end (`cancelled`, for its room binding gone or
/// the stop), which an `expired` read first would contradict.
async fn ended_unoffered(db: &mut AsyncPgConnection, d: &Demand, q: &Queued) -> Result<bool> {
    if q.state != "blocked" || blocked_on_usage(db, &d.id).await? {
        return Ok(false);
    }
    let now = clock(db).await?;
    Ok(worked_out_end(db, &d.intake_id, now).await?.is_some())
}
pub(super) async fn status(
    db: &mut AsyncPgConnection,
    d: &Demand,
) -> Result<SharedBudgetDemandStatus> {
    let q = queued(db, &d.intake_id).await?;
    let pin = latest_pin(db, &d.id).await?;
    let s = started(db, &d.id).await?;
    let b = binding(db, &d.id).await?;
    let terminal=sql_query("SELECT reason AS payload FROM hagency_agent_v1.management_shared_budget_demand_terminals WHERE demand_id=$1")
        .bind::<Text,_>(&d.id).get_result::<Json>(db).await.optional()?;
    let blocked=sql_query("SELECT reason AS payload FROM hagency_agent_v1.management_shared_budget_demand_blocks WHERE demand_id=$1 AND budget_revision=$2")
        .bind::<Text,_>(&d.id).bind::<BigInt,_>(pin.budget_revision).get_result::<Json>(db).await.optional()?;
    let original_block = original_block(db, &d.id).await?;
    let state = if b.is_some() {
        "bound".into()
    } else if let Some(t) = terminal {
        t.payload
    } else if s.is_some() && !matches!(q.state.as_str(), "pending" | "blocked" | "bound") {
        // Its start was committed, and the message ended (a stop, its time)
        // before a process took it: that end stands (`terminal`).
        q.state.clone()
    } else if let Some(s) = &s
        && ended_unrecorded(db, d, &q, s).await?
    {
        "head_changed".into()
    } else if s.is_some() {
        "start_committed".into()
    } else if let Some(b) = blocked {
        b.payload
    } else if !matches!(q.state.as_str(), "pending" | "blocked") {
        q.state.clone()
    } else if ended_unoffered(db, d, &q).await? {
        "expired".into()
    } else {
        "offered".into()
    };
    Ok(SharedBudgetDemandStatus {
        offer: offer(d, &q)?,
        demand_digest: d.digest.clone(),
        state,
        execution_budget: pin,
        original_block,
        runtime_command_id: s
            .map(|s| s.runtime_id)
            .or_else(|| b.as_ref().map(|b| b.runtime_command_id.clone())),
        binding: b,
    })
}
/// The next message of the budget queue. A message blocked when it arrived
/// has no demand and never gets one, and one whose room binding is gone
/// cannot be offered again: neither holds back the messages after it (the
/// status reads their ends).
pub(super) async fn oldest(
    db: &mut AsyncPgConnection,
    id: &str,
    revision: i64,
) -> Result<Option<Queued>> {
    let start = super::period_start(db, id).await?;
    Ok(sql_query("SELECT q.* FROM hagency_agent_v1.management_shared_intake q LEFT JOIN hagency_agent_v1.management_shared_demands d ON d.intake_id=q.id WHERE q.assignment_id=$1 AND q.control_revision=$2 AND q.received_at_ms>=$3 AND (q.state='pending' OR (q.state='blocked' AND d.id IS NOT NULL)) AND (q.room_binding_id IS NULL OR EXISTS(SELECT 1 FROM hagency_agent_v1.shared_room_memberships m WHERE m.binding_id=q.room_binding_id AND m.binding_generation=q.room_binding_generation)) AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_budget_demand_bindings b WHERE b.demand_id=d.id) AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_budget_demand_terminals t WHERE t.demand_id=d.id) ORDER BY q.received_at_ms,q.id LIMIT 1")
        .bind::<Text,_>(id).bind::<BigInt,_>(revision).bind::<BigInt,_>(start).get_result(db).await.optional()?)
}
async fn block(
    db: &mut AsyncPgConnection,
    d: &Demand,
    pin: &SharedExecutionBudget,
    reason: &str,
    payload: &str,
) -> Result<()> {
    let old=sql_query("SELECT payload,digest FROM hagency_agent_v1.management_shared_budget_demand_blocks WHERE demand_id=$1 AND budget_revision=$2")
        .bind::<Text,_>(&d.id).bind::<BigInt,_>(pin.budget_revision).get_result::<Pin>(db).await.optional()?;
    if let Some(old) = old {
        if old.payload != payload {
            return Err(Error::Conflict("shared_demand_block_changed"));
        }
        return Ok(());
    }
    sql_query("INSERT INTO hagency_agent_v1.management_shared_budget_demand_blocks VALUES($1,$2,$3,$4,$5)")
        .bind::<Text,_>(&d.id).bind::<BigInt,_>(pin.budget_revision).bind::<Text,_>(reason).bind::<Text,_>(payload).bind::<Text,_>(hash(payload)).execute(db).await?;
    Ok(())
}
// Always enforce retained control history, even with issuance disabled.
pub(in super::super) async fn current(
    db: &mut AsyncPgConnection,
    r: &Runtime,
    now: i64,
) -> Result<bool> {
    Ok(sql_query("SELECT NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demands d JOIN hagency_agent_v1.management_shared_intake q ON q.id=d.intake_id JOIN hagency_agent_v1.management_shared_controls c ON c.assignment_id=q.assignment_id WHERE (EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_budget_demand_starts s WHERE s.demand_id=d.id AND s.runtime_id=$1) OR EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_budget_demand_bindings b WHERE b.demand_id=d.id AND b.runtime_id=$1)) AND (c.mode<>'running' OR c.revision<>q.control_revision OR q.state NOT IN('pending','blocked','bound') OR (q.expires_at_ms<=$2 AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_budget_demand_bindings b WHERE b.demand_id=d.id)) OR EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_budget_demand_terminals t WHERE t.demand_id=d.id))) AS matched")
        .bind::<Text,_>(&r.id).bind::<BigInt,_>(now).get_result::<Flag>(db).await?.matched)
}
pub(in super::super) async fn linked(db: &mut AsyncPgConnection, id: &str) -> Result<bool> {
    Ok(sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_budget_demand_starts WHERE runtime_id=$1 UNION ALL SELECT 1 FROM hagency_agent_v1.management_shared_budget_demand_bindings WHERE runtime_id=$1) AS matched")
        .bind::<Text,_>(id).get_result::<Flag>(db).await?.matched)
}
impl DomainStore {
    pub async fn poll_shared_budget_demand(
        &self,
        p: &Principal,
        policy: &ManagementPolicy,
        input: ExecutorPollInput,
    ) -> Result<SharedBudgetDemandPoll> {
        self.poll_shared_budget_demand_inner(p, policy, input, false, false, false)
            .await
    }
    pub async fn poll_shared_budget_demand_v4(
        &self,
        p: &Principal,
        policy: &ManagementPolicy,
        input: ExecutorPollInput,
    ) -> Result<SharedBudgetDemandPoll> {
        self.poll_shared_budget_demand_inner(p, policy, input, true, false, false)
            .await
    }
    pub async fn poll_shared_budget_demand_v5(
        &self,
        p: &Principal,
        policy: &ManagementPolicy,
        input: ExecutorPollInput,
    ) -> Result<SharedBudgetDemandPoll> {
        self.poll_shared_budget_demand_inner(p, policy, input, true, true, false)
            .await
    }
    pub async fn poll_shared_budget_demand_v6(
        &self,
        p: &Principal,
        policy: &ManagementPolicy,
        input: ExecutorPollInput,
    ) -> Result<SharedBudgetDemandPoll> {
        self.poll_shared_budget_demand_inner(p, policy, input, true, true, true)
            .await
    }
    async fn poll_shared_budget_demand_inner(
        &self,
        p: &Principal,
        policy: &ManagementPolicy,
        input: ExecutorPollInput,
        allow_claude: bool,
        allow_octos: bool,
        allow_antigravity: bool,
    ) -> Result<SharedBudgetDemandPoll> {
        enabled_budget(policy)?;
        if let Some(a) = &input.after {
            key(a)?;
        }
        self.db.write_transaction(async|db:&mut AsyncPgConnection|{
            Self::authorize(db,p,0).await?;let(device,generation)=device(p)?;let now=clock(db).await?;
            let ids=sql_query("SELECT a.id FROM hagency_agent_v1.management_shared_assignments a JOIN hagency_agent_v1.management_shared_controls c ON c.assignment_id=a.id WHERE a.executor_owner_user_id=$1 AND a.executor_device_id=$2 AND a.executor_generation=$3 AND NOT hagency_agent_v1.executor_ledger_replaced_request(a.request_id) AND c.mode='running' AND EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_runtimes root WHERE root.assignment_id=a.id AND NOT root.issuance_void AND (root.payload::jsonb->>'version'='1' OR ($5 AND root.payload::jsonb->>'version'='4') OR ($6 AND root.payload::jsonb->>'version'='5') OR ($7 AND root.payload::jsonb->>'version'='6'))) AND EXISTS(SELECT 1 FROM hagency_agent_v1.management_agent_budget_commands bc JOIN hagency_agent_v1.management_agent_budget_results br ON br.command_id=bc.id WHERE bc.request_id=a.request_id AND br.state='applied') AND EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_intake q WHERE q.assignment_id=a.id AND q.control_revision=c.revision AND q.state IN('pending','blocked')) ORDER BY (a.id<=$4),a.id LIMIT 16")
                .bind::<Text,_>(&p.user_id).bind::<Text,_>(device).bind::<BigInt,_>(generation).bind::<Text,_>(input.after.as_deref().unwrap_or("")).bind::<Bool,_>(allow_claude).bind::<Bool,_>(allow_octos).bind::<Bool,_>(allow_antigravity).load::<Id>(db).await?;
            let mut found=None;let mut after=None;
            'scan: for id in ids {after=Some(id.id.clone());let revision=intake::running_revision(db,&id.id).await?;
                // An Agent whose calendar cannot be read is passed over, with
                // a warning, as the v2 poll passes over it; the others are
                // still offered.
                if intake::readable_period_start(db,&id.id,now).await?.is_none(){continue;}
                // Bounded expired-head draining; the next page resumes without
                // replacing event IDs or spinning forever on one expired block.
                for _ in 0..16 {
                    let Some(q)=oldest(db,&id.id,revision).await? else{break};
                    // An Agent this computer cannot be offered a message for
                    // now (its reservation, protocol or run changed) is passed
                    // over, as the v2 poll does; the others are still offered.
                    let w=match authorize(db,p,&q,&self.server,now,true).await {
                        Ok(w)=>w,
                        Err(e@(Error::Conflict(_)|Error::NotFound(_)))=>{
                            tracing::debug!(assignment_id=%id.id,intake_id=%q.id,code=%e,"Shared budget demand passed over");
                            continue 'scan;
                        }
                        Err(e)=>return Err(e),
                    };
                    let Some(h)=head(db,&id.id).await? else{break};
                    let existing=sql_query("SELECT * FROM hagency_agent_v1.management_shared_demands WHERE intake_id=$1").bind::<Text,_>(&q.id).get_result::<Demand>(db).await.optional()?;
                    // A block on usage has ended the message, whatever its
                    // time. Its end is recorded as `head_changed`, the end
                    // every computer keeps of this queue; the block names
                    // the cause, which the status reads. Offer the next.
                    if let Some(d)=&existing&&blocked_on_usage(db,&d.id).await?{terminal(db,d,"head_changed").await?;continue;}
                    if q.expires_at_ms<=now {
                        if let Some(d)=existing{terminal(db,&d,"expired").await?;}else{intake::expire(db,&id.id,now).await?;}continue;
                    }
                    if existing.is_none()&&awaits_first_start(db,&q,&h).await?{break;}
                    let d=if let Some(d)=existing{d}else{ensure(db,&q,&h).await?};let o=offer(&d,&q)?;
                    if super::binding(db,&d.id).await?.is_some(){break;}
                    // The applied budget retired v2 for this Agent. A message v2
                    // started, or ended other than on allowance, can be neither
                    // bound there nor started here: end it, and offer the next.
                    if super::started(db,&d.id).await?.is_some()||ended_in_v2(db,&d.id).await?{terminal(db,&d,"head_changed").await?;continue;}
                    let (pin,_,known)=super::super::super::super::budget::execution_head(db,&w.request_id,&self.server).await?;
                    if started(db,&d.id).await?.is_none(){save_pin(db,&d,&pin).await?;}
                    let s=started(db,&d.id).await?;
                    let expected=s.as_ref().map_or(o.predecessor_command_id.as_str(),|v|v.runtime_id.as_str());
                    if h.id!=expected || s.is_some()&&h.state=="stopped" {terminal(db,&d,"head_changed").await?;continue;}
                    if s.is_none()&&known>=pin.effective_ceiling_tokens {
                        let payload=wire(&json!({"reason":"budget_blocked","source":"known_consumption_exhausted","executionBudget":pin}))?;block(db,&d,&pin,"budget_blocked",&payload).await?;break;
                    }
                    // An old live process is never upgraded in place.
                    if s.is_none()&&h.state!="stopped"&&runtime_version(&h)?!=3 {break;}
                    let value=status(db,&d).await?;
                    if matches!(value.state.as_str(),"offered"|"start_committed"){found=Some(value);break 'scan;}
                    break;
                }
            }
            record_discovery(db,p,true).await?;
            Ok(SharedBudgetDemandPoll{demand:found,next_after:after})
        }).await
    }
    pub async fn recover_shared_budget_demand(
        &self,
        p: &Principal,
        id: &str,
        input: SharedDemandRecoverInput,
    ) -> Result<SharedBudgetDemandStatus> {
        key(id)?;
        self.db
            .read_transaction(async |db: &mut AsyncPgConnection| {
                Self::authorize_identity(db, p, 0).await?;
                let d = load(db, id).await?;
                let q = queued(db, &d.intake_id).await?;
                let now = clock(db).await?;
                authorize(db, p, &q, &self.server, now, false).await?;
                if d.digest != input.demand_digest {
                    return Err(Error::Conflict("shared_demand_changed"));
                }
                status(db, &d).await
            })
            .await
    }
    pub async fn shared_budget_demand_work_binding(
        &self,
        p: &Principal,
        id: &str,
        input: SharedDemandWorkInput,
    ) -> Result<Option<SharedDemandWorkBinding>> {
        key(id)?;
        self.db.read_transaction(async|db:&mut AsyncPgConnection|{
            Self::authorize_identity(db,p,0).await?;let row=sql_query("SELECT runtime_id,payload,digest FROM hagency_agent_v1.management_shared_work WHERE id=$1").bind::<Text,_>(id).get_result::<Started>(db).await.map_err(hidden)?;let r=runtime(db,&row.runtime_id).await?;owner(&original(db,&r).await?,p)?;WorkProtocol::Budget.check(&r)?;
            if row.digest!=input.work_digest||r.digest!=input.runtime_command_digest{return Err(Error::Conflict("shared_work_changed"));}
            let did=sql_query("SELECT demand_id AS id FROM hagency_agent_v1.management_shared_budget_demand_bindings WHERE work_id=$1").bind::<Text,_>(id).get_result::<Id>(db).await.optional()?;let Some(did)=did else{return Ok(None)};let d=load(db,&did.id).await?;let q=queued(db,&d.intake_id).await?;
            Ok(Some(SharedDemandWorkBinding{offer:offer(&d,&q)?,demand_digest:d.digest.clone(),binding:binding(db,&d.id).await?.ok_or(Error::Conflict("shared_binding_missing"))?}))
        }).await
    }
}
/// Called in the existing live work-poll transaction, after current Matrix
/// observation. Only one work item can ever be attached to a one-turn process.
pub(in super::super) async fn promote(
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
    enabled_budget(policy)?;
    let revision = intake::running_revision(db, &r.assignment_id).await?;
    intake::expire(db, &r.assignment_id, now).await?;
    let Some(q) = oldest(db, &r.assignment_id, revision).await? else {
        return Ok(());
    };
    if !matches!(q.state.as_str(), "pending" | "blocked") || q.expires_at_ms <= now {
        return Ok(());
    }
    let w = authorize(db, p, &q, server, now, true).await?;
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
    let pin = budget_attempts::attempt_command(r, server)?.execution_budget;
    if started(db, &d.id).await?.is_none() {
        save_pin(db, &d, &pin).await?;
    }
    let o = offer(&d, &q)?;
    let prior = started(db, &d.id).await?;
    if prior
        .as_ref()
        .map_or(o.predecessor_command_id.as_str(), |s| s.runtime_id.as_str())
        != r.id
        || super::started(db, &d.id).await?.is_some()
        || super::binding(db, &d.id).await?.is_some()
        || original_block(db, &d.id)
            .await?
            .is_some_and(|b| b.reason != "budget_blocked")
    {
        return Err(Error::Conflict("shared_demand_not_current"));
    }
    let s = status(db, &d).await?;
    if !matches!(s.state.as_str(), "offered" | "start_committed") {
        return Ok(());
    }
    let _ = w;
    if known(db, &r.assignment_id).await? >= pin.effective_ceiling_tokens {
        block(
            db,
            &d,
            &pin,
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
        "INSERT INTO hagency_agent_v1.management_shared_budget_demand_bindings(demand_id,work_id,runtime_id,payload,digest,budget_revision) VALUES($1,$2,$3,$4,$5,$6)",
    )
    .bind::<Text, _>(&d.id)
    .bind::<Text, _>(&v.id)
    .bind::<Text, _>(&r.id)
    .bind::<Text, _>(wire(&b)?)
    .bind::<Text, _>(allocation_digest(&b)?)
    .bind::<BigInt,_>(pin.budget_revision)
    .execute(db)
    .await?;
    sql_query("UPDATE hagency_agent_v1.management_shared_intake SET state='bound',reason=NULL WHERE id=$1 AND state='pending'").bind::<Text,_>(&q.id).execute(db).await?;
    Ok(())
}

#[cfg(test)]
mod block_compatibility_tests {
    use super::*;
    #[test]
    fn original_budget_block_accepts_only_authenticated_legacy_or_matching_object() {
        for payload in [
            r#""known_consumption_exhausted""#,
            r#"{"reason":"budget_blocked","source":"known_consumption_exhausted"}"#,
        ] {
            let proof = original_block_evidence(Block {
                reason: "budget_blocked".into(),
                payload: payload.into(),
                digest: hash(payload),
            })
            .unwrap();
            assert_eq!(
                proof.payload_digest,
                allocation_digest(&serde_json::from_str::<serde_json::Value>(payload).unwrap())
                    .unwrap()
            );
        }
        for (reason, payload, digest) in [
            (
                "other",
                r#""known_consumption_exhausted""#,
                hash(r#""known_consumption_exhausted""#),
            ),
            ("budget_blocked", r#""other""#, hash(r#""other""#)),
            (
                "budget_blocked",
                r#"{"reason":"other"}"#,
                hash(r#"{"reason":"other"}"#),
            ),
            (
                "budget_blocked",
                r#""known_consumption_exhausted""#,
                "0".repeat(64),
            ),
        ] {
            assert!(
                original_block_evidence(Block {
                    reason: reason.into(),
                    payload: payload.into(),
                    digest
                })
                .is_err()
            );
        }
    }
}
