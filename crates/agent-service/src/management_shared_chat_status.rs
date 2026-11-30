//! Read-only chat status from retained intake and exact work/reply evidence.
use super::*;

#[derive(QueryableByName)]
struct ChatStatus {
    #[diesel(sql_type = Text)]
    payload: String,
}
/// A row of an encrypted message never admitted, and whether its message
/// is one that takes no place among the 16 (`query`).
#[derive(QueryableByName)]
struct Candidate {
    #[diesel(sql_type = Text)]
    payload: String,
    #[diesel(sql_type = Bool)]
    unread: bool,
}
#[derive(QueryableByName)]
struct Shown {
    #[diesel(sql_type = Text)]
    id: String,
    #[diesel(sql_type = Text)]
    assignment_id: String,
}
#[derive(QueryableByName)]
struct Assignment {
    #[diesel(sql_type = Text)]
    id: String,
}

use super::super::super::e2ee::CANDIDATE_KEPT_MS;
use crate::identity::CLAIM_WINDOW_MS;
use crate::management_pool_types::budget_state;

// An end this status works out is read one claim window late, which keeps a
// poll that binds the message before that end from committing after the read.
const _: () = assert!(hagency_db_runtime::OPERATION_TIMEOUT.as_millis() <= CLAIM_WINDOW_MS as u128);

/// Whether the Agent's reservation stands now: the check a new message meets
/// when it arrives and the polls make before they offer one (neither the
/// reservation nor its intent is fenced, and its time is not over).
async fn reservation_stands(
    db: &mut AsyncPgConnection,
    id: &str,
    server: &str,
    now: i64,
) -> Result<bool> {
    super::super::super::intake::stands(db, id, server, now).await
}

#[cfg(test)]
impl DomainStore {
    /// The two parts of the one rule of whether the Agent of `assignment`
    /// serves a new message in `room` at `now`, read in one of the service's
    /// transactions: the database's (`shared_agent_serves()`) and the
    /// service's check of the reservation. The Agent serves when both say
    /// so. This status reads both on the reservation a copy would meet
    /// (`addressee`, `SERVES`), and the release at a process's fence on the
    /// message's own (`demands::release_terms`).
    pub(crate) async fn shared_agent_serves_at(
        &self,
        assignment: &str,
        room: &str,
        now: i64,
    ) -> Result<(bool, bool)> {
        self.db
            .transaction(async |db| {
                let serves =
                    sql_query("SELECT hagency_agent_v1.shared_agent_serves($1,$2,$3) AS matched")
                        .bind::<Text, _>(assignment)
                        .bind::<Text, _>(room)
                        .bind::<BigInt, _>(now)
                        .get_result::<Flag>(db)
                        .await?
                        .matched;
                Ok((
                    serves,
                    reservation_stands(db, assignment, &self.server, now).await?,
                ))
            })
            .await
    }
}

/// The reservation a copy of a message to the Agent of assignment `id` would
/// meet: the Agent's live assignment, if it has one. A copy goes to the Agent
/// by its Matrix ID, which belongs to the Agent and stays with it when it is
/// reserved again (a pool Agent's successor keeps it), so that is the
/// assignment the copy reaches, whichever one the message itself was given.
/// At most one assignment of an Agent is live.
async fn addressee(db: &mut AsyncPgConnection, id: &str) -> Result<Option<String>> {
    Ok(sql_query(
        "SELECT x.id FROM hagency_agent_v1.management_shared_assignments a \
         JOIN hagency_agent_v1.management_shared_assignments x ON x.agent_id=a.agent_id \
         WHERE a.id=$1 AND x.state='pending_native'",
    )
    .bind::<Text, _>(id)
    .get_result::<Assignment>(db)
    .await
    .optional()?
    .map(|x| x.id))
}

/// Where the two periods of a message to the Agent of assignment `id` began
/// as of `at` (0: it has none), each Agent's read once (`read`): the Agent's
/// own, in which the message is answered, and that of the reservation a copy
/// of it would meet (its `addressee`), by which whether a copy could run is
/// read.
async fn starts(
    db: &mut AsyncPgConnection,
    read: &mut std::collections::HashMap<String, (i64, i64)>,
    id: &str,
    at: i64,
) -> Result<(i64, i64)> {
    if let Some(starts) = read.get(id) {
        return Ok(*starts);
    }
    let own = readable_start(db, id, at).await?;
    let copy = match addressee(db, id).await? {
        Some(x) if x != id => readable_start(db, &x, at).await?,
        _ => own,
    };
    read.insert(id.to_owned(), (own, copy));
    Ok((own, copy))
}
/// Where the period of the reservation of assignment `id` began as of `at`.
/// One whose calendar cannot be read (a time zone the time zone database no
/// longer knows, say) is read as one without periods (0), with a warning:
/// its messages are listed without their period end, and the room's other
/// messages as ever. A database failure ends the read.
async fn readable_start(db: &mut AsyncPgConnection, id: &str, at: i64) -> Result<i64> {
    use super::super::super::intake::period_start;
    match period_start(db, id, at).await {
        Err(e @ Error::Database(_)) => Err(e),
        Err(e) => {
            tracing::warn!(
                assignment_id = %id,
                code = %e,
                "The chat status reads an Agent whose calendar cannot be read as one without periods"
            );
            Ok(0)
        }
        start => start,
    }
}

/// Whether the Agent of a row (assignment `a`) can serve a new message in the
/// room `{room}` at `{now}`. A copy goes to the Agent by its Matrix ID, so this
/// is read on the reservation the copy would meet (`addressee`, the Agent's
/// live assignment), not on the one the message was given, by the rule that
/// also decides whether a message is given back at its process's fence. The
/// rule has two parts, and the Agent serves when both say so. The database's
/// (`shared_agent_serves()`, migration 2026-12-01-000169): the reservation
/// stands (neither it nor its intent is fenced, and its time is not over), its
/// executor's ledger was not replaced, it runs, and it is a verified member of
/// the room. An Agent with an applied budget serves too, through its own
/// queue. And the service's (`{standing}`, `intake::stands`): the check a new
/// message meets when it arrives and the polls make before they offer one,
/// which also holds the reservation to the command, the people and the device
/// it was approved for. The release reads the same two parts, the service's
/// through the terms it sets for the fence (`demands::release_terms`). The one
/// definition of an available Agent.
/// The Agent is retired when it has no reservation that is not fenced for
/// good: nothing a copy is sent to then can run it, unless the Agent is
/// reserved again (a pool Agent's successor keeps its Matrix ID).
const SERVES: &str = r#"
        LEFT JOIN LATERAL (
            SELECT x.id, x.request_id, xc.mode
            FROM hagency_agent_v1.management_shared_assignments x
            LEFT JOIN hagency_agent_v1.management_shared_controls xc ON xc.assignment_id=x.id
            WHERE x.agent_id=a.agent_id AND x.state='pending_native'
        ) addressee ON true
        CROSS JOIN LATERAL (
            SELECT coalesce(hagency_agent_v1.shared_agent_serves(addressee.id, {room}, {now})
                    AND addressee.id=ANY({standing}::text[]), false) AS available,
                addressee.mode IS NOT DISTINCT FROM 'running' AS runs,
                addressee.id IS NULL
                    OR hagency_agent_v1.executor_ledger_replaced_request(addressee.request_id)
                    OR NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_agent_intents ai
                        WHERE ai.request_id=addressee.request_id AND ai.state<>'fenced') AS retired
        ) serves"#;

pub(super) async fn query(
    db: &mut AsyncPgConnection,
    p: &Principal,
    room: Option<&str>,
    thread: Option<&str>,
    now: i64,
    server: &str,
) -> Result<Vec<Value>> {
    let Some(room) = room else {
        return Ok(Vec::new());
    };
    // The reader's 16 newest messages of the room (or of the thread): their
    // own, and every message to an Agent they own. Each comes with every row
    // the reader is shown of it, one for each of its Agents, so that a
    // message is never listed, nor offered, for only some of them.
    let shown = sql_query(
        r#"
        WITH mine AS (
            SELECT i.id, i.assignment_id, i.event_id, i.received_at_ms
            FROM hagency_agent_v1.management_shared_intake i
            JOIN hagency_agent_v1.management_shared_assignments a ON a.id=i.assignment_id
            WHERE i.event_payload::jsonb->>'room_id'=$3
              AND ($4::text IS NULL OR coalesce(i.event_payload::jsonb->>'thread_root', i.event_id)=$4)
              AND (a.executor_owner_user_id=$1 OR i.event_payload::jsonb->>'sender_mxid'=$2)
        ), newest AS (
            SELECT event_id FROM mine GROUP BY event_id
            ORDER BY max(received_at_ms) DESC, event_id DESC LIMIT 16
        )
        SELECT mine.id, mine.assignment_id FROM mine JOIN newest USING (event_id)
    "#,
    )
    .bind::<Text, _>(&p.user_id)
    .bind::<Text, _>(&p.mxid)
    .bind::<Text, _>(room)
    .bind::<Nullable<Text>, _>(thread)
    .load::<Shown>(db)
    .await?;
    // A message is answered in the period it arrived in. Each Agent's period
    // is read as its poll would read it, so that an end no poll has recorded
    // yet is read all the same; and so is whether its reservation stands.
    //
    // An end that only this read works out (the message's time, or its
    // period, is over) is read one claim window late. A poll binds a message
    // only while its own clock is before that end, and each poll's database
    // operation commits within the claim window of reading that clock or is
    // undone (`OPERATION_TIMEOUT`; only a commit already sent when that time
    // runs out can land a moment later). So when this read says such a
    // message has ended, no binding that could still run it is in flight:
    // its sender is never offered a message that a poll then runs. An end a
    // poll recorded needs no margin, as nothing binds a message after its
    // end is recorded.
    //
    // Two periods are read for each message: its own, in which it is
    // answered, and that of the reservation a copy of it would meet (its
    // `addressee`, below), by which whether a copy could run is read.
    let ended_before = now - CLAIM_WINDOW_MS;
    let mut periods = std::collections::HashMap::new();
    let mut shown_rows = serde_json::Map::new();
    for s in shown {
        let (own, copy) = starts(db, &mut periods, &s.assignment_id, ended_before).await?;
        shown_rows.insert(s.id, json!([own, copy]));
    }
    // Whether the reservation a copy would meet stands, for the Agents of the
    // messages above and of the encrypted ones that wait or waited for a
    // daemon (below), whose records are kept for seven days.
    let encrypted: Vec<String> = sql_query(
        "SELECT DISTINCT c.assignment_id AS id FROM hagency_agent_v1.management_shared_e2ee_candidates c \
         JOIN hagency_agent_v1.management_shared_assignments a ON a.id=c.assignment_id \
         WHERE c.payload::jsonb->>'room_id'=$1 AND c.received_at_ms>$4 \
           AND (a.executor_owner_user_id=$2 OR c.payload::jsonb->>'sender_mxid'=$3)",
    )
    .bind::<Text, _>(room)
    .bind::<Text, _>(&p.user_id)
    .bind::<Text, _>(&p.mxid)
    .bind::<BigInt, _>(now - CANDIDATE_KEPT_MS)
    .load::<Assignment>(db)
    .await?
    .into_iter()
    .map(|c| c.id)
    .collect();
    // For the encrypted messages, the same two periods: their Agent's own,
    // which ends one that still waits as it ends one in the clear, and that
    // of the reservation a copy would meet.
    let mut candidate_starts = serde_json::Map::new();
    for id in &encrypted {
        let (own, copy) = starts(db, &mut periods, id, ended_before).await?;
        candidate_starts.insert(id.clone(), json!([own, copy]));
    }
    let mut standing = Vec::new();
    let mut read = std::collections::HashSet::new();
    for id in periods.keys().cloned().chain(encrypted) {
        if let Some(x) = addressee(db, &id).await?
            && read.insert(x.clone())
            && reservation_stands(db, &x, server, now).await?
        {
            standing.push(x);
        }
    }
    // RoutedEvent uses snake_case. Do not return message bodies, provider output
    // or other participants' intake. Resource owners need not join the room.
    // Each row names its Agent by Matrix ID, which every member of the room
    // already sees, and says whether its reader can send the message again.
    let rows = sql_query(r#"
        SELECT jsonb_build_object(
            'agentId', a.agent_id, 'agentMxid', mx.puppet_mxid,
            'roomId', i.event_payload::jsonb->>'room_id',
            'eventId', i.event_id,
            'fromViewer', i.event_payload::jsonb->>'sender_mxid'=$2,
            -- The reader, its sender, recorded that they sent it again to
            -- this Agent.
            'sentAgain', EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_sent_again s
                WHERE s.room_id=i.event_payload::jsonb->>'room_id' AND s.event_id=i.event_id
                  AND s.agent_mxid=mx.puppet_mxid AND s.sender_mxid=$2),
            'agentAvailable', serves.available,
            'agentRuns', serves.runs,
            'agentRetired', serves.retired,
            'endReason', ended.reason,
            -- A copy sent now could run (`copy_blocked`, below).
            'copyCanRun', NOT copy_blocked.usage AND NOT copy_blocked.allowance,
            -- It could not because of its allowance alone.
            'allowanceSpent', copy_blocked.allowance AND NOT copy_blocked.usage,
            -- The reservation a copy would meet has no periods, so no turn
            -- of one lifts that.
            'noPeriod', periods.copy_start=0,
            'threadRoot', coalesce(i.event_payload::jsonb->>'thread_root', i.event_id),
            'receivedAtMs', i.received_at_ms,
            -- A block on usage has ended the message, in either lane. It
            -- reads as cancelled with its cause in endReason alone: Hagency
            -- Desktop 0.5.0-rc.19 reads the reason usage_unrepresentable as
            -- a wait for usage to be confirmed, and cancelled as an end.
            'state', CASE
                WHEN ended.reason='usage_unrepresentable' THEN 'cancelled'
                WHEN reply.state='sent' THEN 'replied'
                WHEN reply.state IN ('unknown','blocked') THEN 'reply_unknown'
                WHEN w.state='completed' THEN 'reply_pending'
                WHEN w.state='started' AND (r.state<>'qualified' OR r.activity_until_ms<=$4) THEN 'unknown'
                WHEN lapsed_work.work_id IS NOT NULL THEN 'expired'
                WHEN w.state IS NOT NULL AND w.state NOT IN ('queued','acknowledged') THEN w.state
                WHEN queue.status IS NOT NULL THEN queue.status
                WHEN w.state IS NOT NULL THEN w.state
                ELSE i.state END,
            'reason', CASE WHEN ended.reason='usage_unrepresentable' THEN NULL
                WHEN queue.status IS NOT NULL THEN queue.reason
                -- Accepted, never begun, and withdrawn: its process ended,
                -- or a budget was applied first, or its 24 hours or its
                -- period ran out while its process had not begun it. A
                -- start is recorded for accepted work only, so nothing of
                -- this message has run or will.
                WHEN w.state='cancelled' AND w.started_at_ms IS NULL THEN ended.reason
                -- A message given back by a process that ended before its
                -- turn, which then ended without one, reads as any end of a
                -- waiting message: `head_changed`, with its block's cause as
                -- `endReason` (the causes of a v2 end, below). Hagency Desktop reads
                -- that as "did not process" when the row names the Agent; a
                -- released Hagency Desktop up to rc.19 shows "Message could
                -- not start". Neither reads these values of `endReason`.
                ELSE i.reason END,
            'resourceRecovery', CASE WHEN queue.reason='budget_blocked' AND req.id IS NOT NULL
                THEN jsonb_build_object('requestId',req.id,'role',
                    CASE WHEN req.administrator_user_id=$1 THEN 'owner' ELSE 'manager' END) END,
            'budgetBlock', CASE WHEN queue.reason='budget_blocked' THEN budget_block.payload::jsonb END,
            -- The reader may review the Agent's original task records: they
            -- manage the Agent, or administer its project or its pool. The
            -- rule of the review's own list (shared_work_index), so that it
            -- lists this Agent for them.
            'viewerCanReview', EXISTS(SELECT 1 FROM hagency_agent_v1.management_agent_requests q
                LEFT JOIN hagency_agent_v1.management_project_authorities pa ON pa.plan_id=q.plan_id
                WHERE q.id=a.request_id
                  AND ((q.plan_id IS NOT NULL AND (q.manager_user_id=$1 OR pa.administrator_user_id=$1))
                    OR (q.pool_contribution_id IS NOT NULL
                        AND (q.manager_user_id=$1 OR q.administrator_user_id=$1))))
        )::text AS payload
        FROM hagency_agent_v1.management_shared_intake i
        JOIN jsonb_each($3::jsonb) shown(intake_id, starts) ON shown.intake_id=i.id
        -- Where the message's own period began, and where the period of the
        -- reservation a copy would meet began (0: it has none).
        CROSS JOIN LATERAL (
            SELECT (shown.starts->>0)::bigint AS own_start, (shown.starts->>1)::bigint AS copy_start
        ) periods
        JOIN hagency_agent_v1.management_shared_assignments a ON a.id=i.assignment_id
        LEFT JOIN hagency_agent_v1.management_agent_matrix mx ON mx.assignment_id=a.id
        LEFT JOIN hagency_agent_v1.management_shared_controls control ON control.assignment_id=a.id
        LEFT JOIN hagency_agent_v1.management_agent_requests req ON req.id=a.request_id
            AND req.pool_contribution_id IS NOT NULL AND $1 IN (req.manager_user_id,req.administrator_user_id)
        LEFT JOIN LATERAL (
            SELECT hagency_agent_v1.shared_executor_protocol_reason(
                a.executor_owner_user_id,a.executor_device_id,a.executor_generation,$4) AS reason
        ) protocol ON true
{serves}
        LEFT JOIN hagency_agent_v1.management_shared_event_pins pin
            ON pin.assignment_id=i.assignment_id AND pin.event_id=i.event_id
        LEFT JOIN hagency_agent_v1.management_shared_work w ON w.id=pin.work_id
        -- Its work was given up when its 24 hours, or its period, ran out
        -- before its process began it (`lapse_unbegun`).
        LEFT JOIN hagency_agent_v1.management_shared_work_expiries lapsed_work ON lapsed_work.work_id=w.id
        LEFT JOIN hagency_agent_v1.management_shared_runtimes r ON r.id=w.runtime_id
        LEFT JOIN hagency_agent_v1.management_shared_replies reply ON reply.work_id=w.id
        LEFT JOIN hagency_agent_v1.management_shared_demands d ON d.intake_id=i.id
        -- How v2 ended the message: a block other than on allowance. v2 ends
        -- only a message that still waits (the database refuses any other),
        -- so this is its first end; the budget queue records an end of its
        -- own for such a message only to move past it.
        LEFT JOIN LATERAL (
            SELECT coalesce(CASE WHEN jsonb_typeof(b.payload::jsonb)='string'
                THEN b.payload::jsonb#>>'{}' END, b.reason) AS reason
            FROM hagency_agent_v1.management_shared_demand_blocks b
            WHERE b.demand_id=d.id AND b.reason<>'budget_blocked'
        ) v2_end ON true
        -- The budget queue's end. Its `expired` is the end the intake records
        -- as `event_expired` (the message waited out its time), and reads so.
        -- A block on usage ends the message at once, as it does without a
        -- budget: the budget poll records that end as `head_changed`, the
        -- end every computer keeps, and the block names its cause, read here
        -- before the poll has recorded it too. No block follows an end (the
        -- database refuses it), so this is the message's first end. The
        -- queue records its end only for a message that has not ended, or
        -- that v2 ended (above), and records it on the intake as well, which
        -- every later end (a stop, its time, a fence) then leaves as it is.
        LEFT JOIN LATERAL (
            SELECT CASE
                WHEN EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_budget_demand_blocks u
                    WHERE u.demand_id=d.id AND u.reason='usage_unrepresentable')
                    THEN 'usage_unrepresentable'
                ELSE (SELECT CASE x.reason WHEN 'expired' THEN 'event_expired' ELSE x.reason END
                    FROM hagency_agent_v1.management_shared_budget_demand_terminals x WHERE x.demand_id=d.id)
                END AS reason
        ) t ON true
        LEFT JOIN LATERAL (
            SELECT max(br.budget_revision) AS revision
            FROM hagency_agent_v1.management_agent_budget_commands bc
            JOIN hagency_agent_v1.management_agent_budget_results br ON br.command_id=bc.id
            WHERE bc.request_id=a.request_id AND br.state='applied'
        ) applied ON true
        -- The same for the reservation a copy would meet (its addressee).
        LEFT JOIN LATERAL (
            SELECT max(br.budget_revision) AS revision
            FROM hagency_agent_v1.management_agent_budget_commands bc
            JOIN hagency_agent_v1.management_agent_budget_results br ON br.command_id=bc.id
            WHERE bc.request_id=addressee.request_id AND br.state='applied'
        ) copy_applied ON true
        -- Without an applied budget, the Agent's allowance in a period is
        -- its reservation's tokens, and the demand poll blocks every message
        -- before offering it once the Agent's known use in the period has
        -- reached them, a copy as well, whatever ended the message it copies.
        -- Known use only grows, and the reservation does not change, so
        -- while that holds in the period read here a copy would be blocked
        -- so. Read on the reservation the copy would meet: one the Agent was
        -- given again has an allowance of its own. The rule of an encrypted
        -- message's row too. Tokens that work still in flight holds are not
        -- counted: the computer may block a copy on those, but only until
        -- that work ends.
        LEFT JOIN LATERAL (
            SELECT (SELECT coalesce(sum(sw.known_consumed_tokens), 0)
                    FROM hagency_agent_v1.management_shared_work sw
                    JOIN hagency_agent_v1.management_shared_runtimes sr ON sr.id=sw.runtime_id
                    WHERE sr.assignment_id=addressee.id AND sw.created_at_ms>=periods.copy_start)
                >= (SELECT (ri.payload::jsonb->>'requestedTokens')::bigint
                    FROM hagency_agent_v1.management_agent_intents ri
                    WHERE ri.request_id=addressee.request_id) AS spent
            WHERE copy_applied.revision IS NULL
        ) allowance ON true
        LEFT JOIN LATERAL (
            SELECT b.payload,b.reason FROM hagency_agent_v1.management_shared_demand_blocks b
            WHERE b.demand_id=d.id AND (b.reason<>'budget_blocked' OR applied.revision IS NULL)
            UNION ALL
            SELECT b.payload,b.reason FROM hagency_agent_v1.management_shared_budget_demand_blocks b
            WHERE b.demand_id=d.id AND b.budget_revision=applied.revision
        ) budget_block ON true
        -- An end of a message that could still be offered (one that waits,
        -- or waits for allowance) which no write has recorded yet: what the
        -- next poll would record (intake::expire, the budget poll). Read
        -- here, nothing is written.
        LEFT JOIN LATERAL (
            SELECT CASE e.reason WHEN 'event_expired' THEN 'expired'
                                 WHEN 'head_changed' THEN 'blocked'
                                 WHEN 'assignment_authority_changed' THEN 'blocked'
                                 ELSE 'cancelled' END AS state,
                   e.reason
            FROM (SELECT CASE
                WHEN i.room_binding_id IS NOT NULL AND NOT EXISTS(
                    SELECT 1 FROM hagency_agent_v1.shared_room_memberships m
                    WHERE m.binding_id=i.room_binding_id AND m.binding_generation=i.room_binding_generation)
                    THEN 'room_authority_changed'
                WHEN i.expires_at_ms<=$6 OR i.received_at_ms<periods.own_start
                    THEN 'event_expired'
                -- Only a stop changes the revision, and nothing is offered
                -- for an older one.
                WHEN control.mode IS DISTINCT FROM 'running' OR control.revision<>i.control_revision
                    THEN 'explicit_stop'
                -- Its reservation is fenced for good. The fence records
                -- this end of a message that waits (migration 000162); one
                -- that waits for allowance is recorded as blocked already,
                -- and its end is read here.
                WHEN a.state='fenced' THEN 'assignment_authority_changed'
                -- Started under a protocol an applied budget retired: it can
                -- neither be bound there nor started in the budget's (the
                -- budget poll ends it so).
                WHEN applied.revision IS NOT NULL AND EXISTS(
                    SELECT 1 FROM hagency_agent_v1.management_shared_demand_starts s WHERE s.demand_id=d.id)
                    THEN 'head_changed'
                END AS reason) e
            WHERE e.reason IS NOT NULL AND w.id IS NULL
              AND (i.state='pending' OR (i.state='blocked' AND i.reason='budget_blocked'))
        ) lapse ON true
        LEFT JOIN LATERAL (
            SELECT CASE WHEN t.reason='event_expired' THEN 'expired'
                        WHEN t.reason IS NULL AND lapse.state IS NOT NULL THEN lapse.state
                        WHEN reason IS NULL THEN 'pending' ELSE 'blocked' END AS status, reason
            FROM (SELECT coalesce(t.reason, lapse.reason, protocol.reason, budget_block.reason,
                CASE WHEN i.reason='budget_blocked' AND applied.revision IS NOT NULL THEN NULL ELSE i.reason END) AS reason) reasons
            -- A message v2 blocked other than on allowance has ended there,
            -- and keeps the reason v2 gave it, also once the budget poll has
            -- recorded an end of its own for it. One the budget's queue
            -- ended keeps that end whatever its intake records later.
            WHERE w.started_at_ms IS NULL AND (w.state IS NULL OR w.state IN ('queued','acknowledged'))
              AND (i.state='pending'
                   OR (i.state='blocked' AND i.reason='budget_blocked')
                   OR w.state IN ('queued','acknowledged')
                   OR (t.reason IS NOT NULL AND v2_end.reason IS NULL))
              AND (reason IS NOT NULL OR (i.state='blocked' AND i.reason='budget_blocked' AND applied.revision IS NOT NULL))
        ) queue ON true
        -- Final for this Agent, and no turn began for it: nothing but sending
        -- it again will move it. The value is the reason of the record that
        -- ended it first; a message that still waits, or waits for allowance
        -- in its period, has none. Every record that can end a message is
        -- read here, in the order they can follow one another: work given to
        -- a process was bound when its message still waited, v2 and the
        -- budget queue end only a message that has not ended, and each other
        -- end (a stop, its time, a fence, a replaced ledger) changes only a
        -- message that still waits.
        LEFT JOIN LATERAL (
            SELECT CASE
                WHEN w.started_at_ms IS NOT NULL OR w.state IN ('queued','acknowledged') THEN NULL
                -- Given to a process that ended, or refused it, first; or its
                -- 24 hours or its period ran out before its process began it.
                WHEN w.id IS NOT NULL THEN
                    CASE WHEN lapsed_work.work_id IS NOT NULL THEN 'event_expired' ELSE 'never_started' END
                -- A v2 end names its cause: head_changed (a later process
                -- took the queue), never_started (the wait for the executor
                -- of an attempt that never reported a process is over),
                -- retry_not_requested (the process stopped and its executor
                -- did not ask for a retry), time_bound_stopped (the time
                -- bound gave up a process that had reported),
                -- retry_exhausted, retry_unsupported, budget_applied (below),
                -- or usage_unrepresentable (a block on usage, which nothing
                -- lifts in its period), and for a message whose executor
                -- takes messages back also retry_lapsed (the same wait) or
                -- reoffer_unsupported. One given back whose sender recorded
                -- that they sent it again ends as retry_not_requested.
                WHEN v2_end.reason IS NOT NULL THEN v2_end.reason
                -- A message v2 had started when a budget was applied to its
                -- Agent ends because of that budget, read so before any
                -- record and once the budget's queue has recorded its end
                -- (as `head_changed`); a block v2 records before the queue
                -- does says so too (the first end stays the message's).
                WHEN coalesce(t.reason, lapse.reason)='head_changed' AND applied.revision IS NOT NULL
                    AND EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demand_starts s WHERE s.demand_id=d.id)
                    THEN 'budget_applied'
                -- Ended by the budget's queue, whatever its intake records
                -- later (a stop, its time, a fence).
                WHEN t.reason IS NOT NULL THEN t.reason
                WHEN i.state IN ('cancelled','expired','paused') THEN i.reason
                WHEN i.state='blocked' AND i.reason<>'budget_blocked' THEN i.reason
                ELSE lapse.reason END AS reason
        ) ended ON true
        -- What keeps a copy sent now from running. After a block on usage
        -- (`usage`), the Agent's period has not turned since: the calls the
        -- computer could not account for stay in the period they were made
        -- in, and an Agent without periods has a single one. On allowance
        -- (`allowance`): after a block on it, the budget it was blocked
        -- under is still the applied one and the period has not turned, so
        -- a copy would wait for the same allowance, and end the same way a
        -- day later (a budget applied since lifts it); or, without an
        -- applied budget, the Agent's allowance is still spent (`spent`),
        -- also in a period that has turned since, whatever ended the
        -- message. Neither is ever NULL. All of it is read on the
        -- reservation a copy would meet (its addressee). A block on usage or
        -- under a budget is a fact of the reservation that blocked the
        -- message, and so holds for a copy only where the Agent still has
        -- that reservation: one it was given again keeps its own account.
        CROSS JOIN LATERAL (
            SELECT ended.reason IS NOT DISTINCT FROM 'usage_unrepresentable'
                    AND addressee.request_id IS NOT DISTINCT FROM a.request_id
                    AND i.received_at_ms>=periods.copy_start AS usage,
                (copy_applied.revision IS NOT NULL
                    AND addressee.request_id IS NOT DISTINCT FROM a.request_id
                    AND EXISTS(
                    SELECT 1 FROM hagency_agent_v1.management_shared_budget_demand_blocks ab
                    WHERE ab.demand_id=d.id AND ab.budget_revision=copy_applied.revision
                      AND ab.reason='budget_blocked')
                    AND i.received_at_ms>=periods.copy_start)
                OR allowance.spent IS TRUE AS allowance
        ) copy_blocked
        WHERE a.executor_owner_user_id=$1 OR i.event_payload::jsonb->>'sender_mxid'=$2
        ORDER BY i.received_at_ms DESC, i.id DESC
    "#.replace("{serves}", &SERVES
        .replace("{room}", "i.event_payload::jsonb->>'room_id'")
        .replace("{now}", "$4")
        .replace("{standing}", "$5")))
    .bind::<Text, _>(&p.user_id)
    .bind::<Text, _>(&p.mxid)
    .bind::<Text, _>(Value::Object(shown_rows).to_string())
    .bind::<BigInt, _>(now)
    .bind::<Array<Text>, _>(standing.clone())
    .bind::<BigInt, _>(ended_before)
    .load::<ChatStatus>(db).await?;
    let values = rows
        .into_iter()
        .map(|r| decode(&r.payload).map(present))
        .collect::<Result<Vec<_>>>()?;
    // A message in an encrypted room is kept, until a daemon of its Agent's
    // owner reads it, as a candidate of every Agent that is a verified member
    // of the room, whether it runs or not. Whether it is about one of them is
    // in its ciphertext: the daemon admits it when it mentions the Agent, or
    // when it is a message of the Agent's manager in the Agent's own pool
    // room with no one else in it. The server cannot read the first, nor the
    // second without the room's members, so a candidate's row says neither
    // that it is about its Agent nor that it is not. Its row says what the
    // message reads if it is (`ifMentioned`, below in `unaddressed`), and how
    // to tell (`addressing`): it mentions the Agent (`mention`), or, for a
    // message of the Agent's manager in the Agent's own room of its pool,
    // that or the room holding no one but the two of them and the service
    // (`mention_or_direct`). Expose only this sender's reference (or the
    // resource owner's), never pretend that its encrypted body has already
    // been admitted as work. Cut at a message boundary too: the newest 16
    // such messages, each with every Agent's row. Matrix keeps a message's
    // thread outside its ciphertext, so a candidate has its thread root, read
    // as an admitted message's is: its row names it, and a read of that
    // thread lists it. Its record is kept for seven days, and it is listed
    // while it is kept, never after that (`CANDIDATE_KEPT_MS`, whether or
    // not a later message has deleted it yet).
    //
    // A candidate leaves the list once a computer of its Agent's owner has
    // read it. One that no such computer may ever read stays for its seven
    // days: its Agent did not run when it arrived, or was stopped since, or
    // its reservation is fenced for good (`unread`). The crypto poll hands a
    // candidate out only while its Agent runs and its reservation stands,
    // and an Agent run again after a stop is given a new device, which has
    // no keys for messages sent before it existed: its computer leaves such
    // a candidate unread. A message whose rows are all such candidates takes
    // no place among the 16, so that while an Agent of the room is stopped,
    // messages about no Agent do not push the others out; the newest 16 of
    // them are listed besides. A message with any other row, a candidate
    // that may still be read or one admitted, counts among the 16.
    //
    // A candidate that was never admitted waits (`pending`, or `blocked`
    // with the reason an owner's daemon that cannot read it gives) while it
    // could still run once admitted: its Agent ran when it arrived and has
    // not been stopped since, within its 24 hours, while its room binding
    // stands. Otherwise it has ended, with the end admission would give it,
    // as a message in the clear ends at the same step: it arrived while its
    // Agent did not run (`paused`, with `manual_start_required` or
    // `paused_at_receipt`; `cancelled`, with `before_running_intent`, when
    // the run began after it arrived), its Agent was stopped since
    // (`cancelled`, with `explicit_stop`), its 24 hours or its Agent's period
    // are over (`expired`, with `event_expired`; a message is answered in the
    // period it arrived in), or its reservation is fenced for good
    // (`blocked`, with `assignment_authority_changed`). It is listed so while
    // its record is kept, and offered again by the rule of every other
    // message, its Agent read as above and also only where that Agent's
    // computer can now read an encrypted message. A copy meets the allowance
    // of the reservation it reaches: it is not offered while that reservation
    // has no applied budget and the Agent's known use in its period covers
    // its tokens, as the demand poll would block the copy before offering it
    // (`allowance_spent`). The end of its 24 hours, and of its period, is read
    // one claim window late, as the end of a message's time is above: a
    // confirmation that admits it commits within that window of reading its
    // clock.
    let candidates=sql_query(r#"
        WITH listed AS (SELECT c.event_id, c.received_at_ms, unread.never AS unread, jsonb_build_object(
            'agentId',a.agent_id,'agentMxid',mx.puppet_mxid,
            'roomId',c.payload::jsonb->>'room_id',
            'eventId',c.event_id,
            'threadRoot',coalesce(c.payload::jsonb->>'thread_root',c.event_id),
            'receivedAtMs',c.received_at_ms,
            'addressing',CASE WHEN direct.manager THEN 'mention_or_direct' ELSE 'mention' END,
            'state',CASE WHEN ended.reason='event_expired' THEN 'expired'
                WHEN ended.reason IN ('manual_start_required','paused_at_receipt') THEN 'paused'
                WHEN ended.reason IN ('explicit_stop','before_running_intent') THEN 'cancelled'
                WHEN ended.reason IS NOT NULL OR protocol.reason IS NOT NULL THEN 'blocked'
                ELSE 'pending' END,
            'reason',coalesce(ended.reason,protocol.reason),'endReason',ended.reason,
            'fromViewer',c.payload::jsonb->>'sender_mxid'=$2,
            'sentAgain',EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_sent_again s
                WHERE s.room_id=c.payload::jsonb->>'room_id' AND s.event_id=c.event_id
                  AND s.agent_mxid=mx.puppet_mxid AND s.sender_mxid=$2),
            'agentAvailable',serves.available AND readable.reason IS NULL,
            'agentRuns',serves.runs,'agentRetired',serves.retired,
            'copyCanRun',NOT copy_blocked.allowance,'allowanceSpent',copy_blocked.allowance,
            'noPeriod',periods.copy_start=0
        )::text AS payload
        FROM hagency_agent_v1.management_shared_e2ee_candidates c
        JOIN hagency_agent_v1.management_shared_assignments a ON a.id=c.assignment_id
        LEFT JOIN hagency_agent_v1.management_agent_matrix mx ON mx.assignment_id=a.id
        -- Where its Agent's own period began, and that of the reservation a
        -- copy would meet (0: it has none).
        CROSS JOIN LATERAL (SELECT coalesce(($8::jsonb->a.id->>0)::bigint,0) AS own_start,
            coalesce(($8::jsonb->a.id->>1)::bigint,0) AS copy_start) periods
        LEFT JOIN hagency_agent_v1.management_shared_controls control ON control.assignment_id=a.id
        -- Its Agent was stopped since it arrived: it does not run now, or its
        -- run control is not the one it arrived under (only a stop and a
        -- later run change it; a candidate an older binary made, which has no
        -- revision, is read by whether its run began after the message
        -- arrived).
        CROSS JOIN LATERAL (SELECT coalesce(control.mode IS DISTINCT FROM 'running'
            OR control.revision<>c.control_revision
            OR (c.control_revision IS NULL AND control.running_since_ms>=c.received_at_ms),
            false) AS since) stopped
        -- Its end, the first that holds. It arrived while its Agent did not
        -- run, and was given its end then (`receipt_reason`). Its Agent was
        -- stopped since. A message in the clear that waits is ended at the
        -- stop itself, and keeps that end. Its 24 hours, or its Agent's
        -- period, are over. Its reservation is fenced for good. Admission
        -- gives it the same end (`intake.rs`).
        CROSS JOIN LATERAL (SELECT CASE WHEN c.receipt_reason IS NOT NULL THEN c.receipt_reason
            WHEN stopped.since THEN 'explicit_stop'
            WHEN c.received_at_ms<=$7-86400000 OR c.received_at_ms<periods.own_start
                THEN 'event_expired'
            WHEN a.state='fenced' THEN 'assignment_authority_changed' END AS reason) ended
        -- No computer of its Agent's owner has read it, and none may ever:
        -- its Agent did not run when it arrived, was stopped since, or its
        -- reservation is fenced for good.
        CROSS JOIN LATERAL (SELECT c.state='pending'
            AND (c.receipt_reason IS NOT NULL OR stopped.since OR a.state='fenced') AS never) unread
        CROSS JOIN LATERAL (SELECT hagency_agent_v1.shared_executor_protocol_reason(
            a.executor_owner_user_id,a.executor_device_id,a.executor_generation,$4) AS reason) protocol
        -- Its sender is the Agent's manager, in the Agent's own room of its
        -- pool (no project's space): the daemon admits such a message
        -- unmentioned while no one else is in the room.
        CROSS JOIN LATERAL (SELECT c.room_binding_id IS NULL
            AND mx.room_id IS NOT DISTINCT FROM c.payload::jsonb->>'room_id' AND mx.space_id=''
            AND EXISTS(SELECT 1 FROM hagency_agent_v1.management_agent_requests q
                JOIN hagency_agent_v1.users u ON u.id=a.manager_user_id
                WHERE q.id=a.request_id AND q.pool_contribution_id IS NOT NULL
                  AND u.mxid=c.payload::jsonb->>'sender_mxid') AS manager) direct
        {serves}
        LEFT JOIN LATERAL (SELECT hagency_agent_v1.shared_executor_protocol_reason(
            x.executor_owner_user_id,x.executor_device_id,x.executor_generation,$4) AS reason
            FROM hagency_agent_v1.management_shared_assignments x WHERE x.id=addressee.id) readable ON true
        -- A copy is blocked on allowance before it is offered when the
        -- reservation it reaches has no applied budget and the Agent's known
        -- use in its period covers its tokens (as for a message blocked so).
        LEFT JOIN LATERAL (
            SELECT max(br.budget_revision) AS revision
            FROM hagency_agent_v1.management_agent_budget_commands bc
            JOIN hagency_agent_v1.management_agent_budget_results br ON br.command_id=bc.id
            WHERE bc.request_id=addressee.request_id AND br.state='applied'
        ) copy_applied ON true
        CROSS JOIN LATERAL (
            SELECT copy_applied.revision IS NULL AND coalesce(
                (SELECT coalesce(sum(sw.known_consumed_tokens), 0)
                    FROM hagency_agent_v1.management_shared_work sw
                    JOIN hagency_agent_v1.management_shared_runtimes sr ON sr.id=sw.runtime_id
                    WHERE sr.assignment_id=addressee.id AND sw.created_at_ms>=periods.copy_start)
                >= (SELECT (ri.payload::jsonb->>'requestedTokens')::bigint
                    FROM hagency_agent_v1.management_agent_intents ri
                    WHERE ri.request_id=addressee.request_id), false) AS allowance
        ) copy_blocked
        WHERE c.payload::jsonb->>'room_id'=$3 AND c.state<>'ignored' AND c.received_at_ms>$9
            AND ($5::text IS NULL OR coalesce(c.payload::jsonb->>'thread_root',c.event_id)=$5)
            AND (a.executor_owner_user_id=$1 OR c.payload::jsonb->>'sender_mxid'=$2)
            AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_intake i
                WHERE i.assignment_id=a.id AND i.event_id=c.event_id)
            -- One that has not ended waits while its room binding stands
            -- (the next crypto poll sets aside one whose binding is gone).
            AND (ended.reason IS NOT NULL OR c.room_binding_id IS NULL OR EXISTS(
                SELECT 1 FROM hagency_agent_v1.shared_room_memberships b
                WHERE b.binding_id=c.room_binding_id AND b.binding_generation=c.room_binding_generation))
        ), messages AS (
            -- A message whose rows are all candidates no computer may ever
            -- read, and that has no admitted row this reader is shown (any
            -- the query above may list, so that this cut and that one agree),
            -- takes no place among the 16; the newest 16 such are listed
            -- besides.
            SELECT event_id, max(received_at_ms) AS received_at_ms, bool_and(unread) AND NOT EXISTS(
                SELECT 1 FROM hagency_agent_v1.management_shared_intake i
                JOIN hagency_agent_v1.management_shared_assignments ia ON ia.id=i.assignment_id
                WHERE i.event_id=listed.event_id AND i.event_payload::jsonb->>'room_id'=$3
                  AND ($5::text IS NULL OR coalesce(i.event_payload::jsonb->>'thread_root', i.event_id)=$5)
                  AND (ia.executor_owner_user_id=$1 OR i.event_payload::jsonb->>'sender_mxid'=$2)
            ) AS unread
            FROM listed GROUP BY event_id
        ), newest AS (
            SELECT event_id, unread FROM (SELECT event_id, unread, row_number() OVER (
                PARTITION BY unread ORDER BY received_at_ms DESC, event_id DESC) AS place
                FROM messages) m
            WHERE place<=16
        )
        SELECT listed.payload, newest.unread FROM listed JOIN newest USING (event_id)
    "#.replace("{serves}", &SERVES
        .replace("{room}", "$3")
        .replace("{now}", "$4")
        .replace("{standing}", "$6")))
        .bind::<Text,_>(&p.user_id).bind::<Text,_>(&p.mxid).bind::<Text,_>(room)
        .bind::<BigInt,_>(now).bind::<Nullable<Text>,_>(thread)
        .bind::<Array<Text>,_>(standing).bind::<BigInt,_>(ended_before)
        .bind::<Text,_>(Value::Object(candidate_starts).to_string())
        .bind::<BigInt,_>(now - CANDIDATE_KEPT_MS)
        .load::<Candidate>(db).await?;
    // Whether each row's message is one that takes no place among the 16.
    let mut values: Vec<(bool, Value)> = values.into_iter().map(|v| (false, v)).collect();
    for row in candidates {
        values.push((row.unread, present(decode(&row.payload)?)));
    }
    values.sort_by(|(_, a), (_, b)| {
        b["receivedAtMs"]
            .as_i64()
            .cmp(&a["receivedAtMs"].as_i64())
            .then_with(|| b["eventId"].as_str().cmp(&a["eventId"].as_str()))
    });
    // At most 16 messages, the newest first, each with every row of it: a
    // message is never listed for only some of its Agents, here where the
    // messages that wait for a daemon to read them meet the others. Besides
    // them, at most the 16 newest of the messages that no computer may ever
    // read (above). All rows of a message are of one kind: a message with an
    // admitted row the reader is shown is never of the second.
    let (mut messages, mut unread): (Vec<String>, Vec<String>) = Default::default();
    values.retain(|(never, row)| {
        let messages = if *never { &mut unread } else { &mut messages };
        let event = row["eventId"].as_str().unwrap_or_default();
        if messages.iter().any(|m| m == event) {
            return true;
        }
        if messages.len() == 16 {
            return false;
        }
        messages.push(event.to_owned());
        true
    });
    Ok(values.into_iter().map(|(_, row)| row).collect())
}

/// The row as its reader is shown it: whether they may send its message
/// again, and why not, worked out from the facts the query read, which stay
/// on the server.
fn present(mut value: Value) -> Value {
    let block = value
        .as_object_mut()
        .and_then(|v| v.remove("budgetBlock"))
        .unwrap_or(Value::Null);
    // Publish only the reason, never the private liability digest or
    // another message's details. A zero balance is not proof of spending.
    if let Some(state) = budget_state(&block) {
        value["budgetState"] = json!(state);
    }
    let mut take =
        |key: &str| value.as_object_mut().and_then(|v| v.remove(key)) == Some(json!(true));
    let (sender, available, agent_runs, retired, sent_again) = (
        take("fromViewer"),
        take("agentAvailable"),
        take("agentRuns"),
        take("agentRetired"),
        take("sentAgain"),
    );
    let (copy_runs, allowance_spent, no_period) =
        (take("copyCanRun"), take("allowanceSpent"), take("noPeriod"));
    let end = value
        .as_object_mut()
        .and_then(|v| v.remove("endReason"))
        .filter(Value::is_string);
    let review = value
        .as_object_mut()
        .and_then(|v| v.remove("viewerCanReview"));
    // Its sender has sent it again to this Agent, by their own word, and it
    // ended without a turn: only an offer is withdrawn by that word. A record
    // made while the message waits says nothing until it ends: what it says
    // of a message that then runs, or replies, would not be true.
    let sent_again = sent_again && end.is_some();
    // All that an offer needs but its Agent: the reader sent the
    // message, it ended without a turn, and a copy sent now could run.
    let offerable = sender && copy_runs && end.is_some();
    // The client names the Agent it sends the copy to, from its
    // Matrix ID: a row without one offers nothing.
    let named = value["agentMxid"].is_string();
    value["canSendAgain"] = json!(offerable && named && available && !sent_again);
    // A message sent again is offered no more, and nothing more is said of
    // why. Only its sender can say so, and only they are told.
    if sender && sent_again {
        value["sentAgain"] = json!(true);
    }
    // Why a message that ended is not offered, said only to its sender.
    // Which check of an unavailable Agent failed stays with its owner.
    if sender && end.is_some() && !sent_again {
        let why = if retired {
            // No reservation of the Agent is left that is not fenced for
            // good: nothing a copy is sent to can run it.
            Some("agent_retired")
        } else if allowance_spent {
            // A copy could not run because of its allowance alone,
            // whatever its Agent: it would wait for the same allowance. It
            // can be sent again once the Agent's period turns or a budget
            // is applied; for an Agent without periods, only the latter.
            Some(if no_period {
                "allowance_spent_no_period"
            } else {
                "allowance_spent"
            })
        } else if offerable && !(named && available) {
            // Nothing but its Agent stands in the way.
            Some(match (named, agent_runs) {
                (false, _) => "agent_unnamed",
                (true, false) => "agent_stopped",
                (true, true) => "agent_unavailable",
            })
        } else {
            None
        };
        if let Some(why) = why {
            value["notOfferedBecause"] = json!(why);
        }
    }
    if let Some(end) = end {
        value["endReason"] = end;
    }
    // Said where the client offers to review what the work did: its
    // outcome is unknown.
    if matches!(value["state"].as_str(), Some("unknown" | "reply_unknown"))
        && let Some(review) = review
    {
        value["viewerCanReview"] = review;
    }
    if value.get("addressing").is_some() {
        return unaddressed(value);
    }
    value
}

/// The row of an encrypted message whose addressee the server cannot read
/// (`addressing`, see `query`). What the row would say if the message is
/// about its Agent moves into `ifMentioned` (its state, its reason, and its
/// `endReason` and `notOfferedBecause` when it has them), and whether it
/// could then be sent again into `canSendAgainIfMentioned`. The row itself
/// offers nothing, and its state is one that no client reads as anything
/// (`addressing_unknown`): a client that does not read `addressing` shows
/// nothing for it, never a line about a message that may not be its
/// Agent's.
fn unaddressed(mut value: Value) -> Value {
    let Some(row) = value.as_object_mut() else {
        return value;
    };
    let mut mentioned = serde_json::Map::new();
    for key in ["state", "reason"] {
        mentioned.insert(key.into(), row.remove(key).unwrap_or(Value::Null));
    }
    for key in ["endReason", "notOfferedBecause"] {
        if let Some(said) = row.remove(key) {
            mentioned.insert(key.into(), said);
        }
    }
    let offer = row.remove("canSendAgain").unwrap_or(json!(false));
    row.insert("canSendAgainIfMentioned".into(), offer);
    row.insert("canSendAgain".into(), json!(false));
    row.insert("state".into(), json!("addressing_unknown"));
    row.insert("ifMentioned".into(), Value::Object(mentioned));
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_state_preserves_known_lower_bound_and_old_evidence() {
        let exhausted = "known_consumption_exhausted";
        for block in [
            json!(exhausted),
            json!({"reason":exhausted}),
            json!({"reason":"budget_blocked","source":exhausted}),
        ] {
            assert_eq!(budget_state(&block), Some("exhausted"));
        }
        for (known, complete, expected) in [
            (99, false, Some("usage_unresolved")),
            (100, false, Some("exhausted")),
            (104, false, Some("exhausted")),
            (100, true, Some("exhausted")),
            (90, true, None),
        ] {
            let block = json!({"budget":{"knownConsumedTokens":known,"allocatedTokens":100,"usageComplete":complete}});
            assert_eq!(budget_state(&block), expected);
        }
        assert_eq!(budget_state(&json!({"budget":{"remainingTokens":0}})), None);
    }

    /// A row of an encrypted message whose addressee the server cannot read
    /// says what it would say if the message is about its Agent, and offers
    /// nothing itself.
    #[test]
    fn a_row_whose_addressee_is_unknown_says_only_what_it_would_be() {
        let row = |state: &str, reason: Value, end: Value| {
            json!({"agentId":"a","agentMxid":"@agent:example.org","roomId":"!room",
                "eventId":"$event","threadRoot":"$event","receivedAtMs":1,
                "addressing":"mention","state":state,"reason":reason,"endReason":end,
                "fromViewer":true,"agentAvailable":true,"agentRuns":true,"agentRetired":false,
                "copyCanRun":true,"allowanceSpent":false,"noPeriod":false})
        };
        let shown = |mut value: Value| {
            assert!(value.get("fromViewer").is_none());
            value.as_object_mut().unwrap().remove("receivedAtMs");
            value
        };
        assert_eq!(
            shown(present(row(
                "expired",
                json!("event_expired"),
                json!("event_expired")
            ))),
            json!({"agentId":"a","agentMxid":"@agent:example.org","roomId":"!room",
                "eventId":"$event","threadRoot":"$event","addressing":"mention",
                "state":"addressing_unknown","canSendAgain":false,"canSendAgainIfMentioned":true,
                "ifMentioned":{"state":"expired","reason":"event_expired","endReason":"event_expired"}})
        );
        let mut spent = row("expired", json!("event_expired"), json!("event_expired"));
        spent["copyCanRun"] = json!(false);
        spent["allowanceSpent"] = json!(true);
        let spent = present(spent);
        assert_eq!(
            json!([
                spent["canSendAgainIfMentioned"],
                spent["ifMentioned"]["notOfferedBecause"],
                spent.get("notOfferedBecause")
            ]),
            json!([false, "allowance_spent", null])
        );
        assert_eq!(
            shown(present(row("pending", Value::Null, Value::Null))),
            json!({"agentId":"a","agentMxid":"@agent:example.org","roomId":"!room",
                "eventId":"$event","threadRoot":"$event","addressing":"mention",
                "state":"addressing_unknown","canSendAgain":false,"canSendAgainIfMentioned":false,
                "ifMentioned":{"state":"pending","reason":null}})
        );
    }
}
