use super::*;
#[derive(QueryableByName)]
struct Clock {
    #[diesel(sql_type=BigInt)]
    now: i64,
}
use crate::management_shared_work_types::{SharedWorkRecoverInput, SharedWorkResultUpload};
use crate::{management_agent_budget_types::*, management_shared_budget_types::*};

pub(super) async fn apply_delta(
    f: &Fixture,
    r: &ManagedAgentRequest,
    admin: &Actor,
    amount: i64,
    revision: i64,
) -> SharedExecutionBudget {
    let b = f
        .domain
        .agent_budget(&f.outsider.p, &f.policy, &r.id)
        .await
        .unwrap();
    let t = f
        .domain
        .request_agent_topup(
            &f.outsider.p,
            &f.policy,
            &r.id,
            RequestAgentTopUp {
                approve_immediately: false,
                owner_funded: false,
                command_id: format!("delta_{revision}"),
                expected_request_revision: r.revision,
                expected_assignment_generation: 1,
                expected_budget_revision: b.budget_revision,
                expected_budget_digest: b.budget_digest,
                add_tokens: amount,
                purpose: "Existing approved agent continuation".into(),
            },
        )
        .await
        .unwrap();
    f.domain
        .decide_agent_topup(
            &admin.p,
            &f.policy,
            &t.top_up.id,
            DecideAgentTopUp {
                command_id: format!("approve_{revision}"),
                expected_revision: 1,
                expected_authority_revision: 1,
                decision: Decision::Approve,
            },
        )
        .await
        .unwrap();
    let d = f
        .domain
        .poll_agent_budget(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .unwrap();
    let c = &d.command;
    let receipt = AgentBudgetReceipt {
        version: 1,
        command_id: c.command_id.clone(),
        command_digest: d.command_digest.clone(),
        top_up_id: c.top_up_id.clone(),
        agent_reservation_id: c.reserve_receipt.agent_reservation_id.clone().unwrap(),
        assignment_id: c.assignment_id.clone(),
        original_reserve_receipt_digest: c.reserve_receipt_digest.clone(),
        state: "applied".into(),
        expected_budget_revision: c.expected_budget_revision,
        previous_budget_digest: c.expected_budget_digest.clone(),
        budget_revision: c.expected_budget_revision + 1,
        budget_digest: next_budget_digest(c, revision).unwrap(),
        previous_ceiling_tokens: c.expected_ceiling_tokens,
        applied_delta_tokens: c.add_tokens,
        effective_ceiling_tokens: c.expected_ceiling_tokens + c.add_tokens,
        ledger_revision: revision,
        period_key: c.reserve_command.period_key.clone(),
        reason: None,
    };
    f.domain
        .record_agent_budget(
            &f.owner.p,
            &c.command_id,
            AgentBudgetResult {
                command_digest: d.command_digest.clone(),
                token: d.token,
                receipt: receipt.clone(),
            },
        )
        .await
        .unwrap();
    SharedExecutionBudget {
        version: 1,
        original_reserve_receipt_digest: c.reserve_receipt_digest.clone(),
        budget_revision: receipt.budget_revision,
        budget_digest: receipt.budget_digest.clone(),
        effective_ceiling_tokens: receipt.effective_ceiling_tokens,
        applied_command_id: c.command_id.clone(),
        applied_command_digest: d.command_digest,
        applied_receipt_digest: allocation_digest(&receipt).unwrap(),
    }
}
async fn fixture() -> (
    Fixture,
    ManagedAgentRequest,
    Actor,
    MatrixFixture,
    SharedBudgetAttemptStartInput,
) {
    let (mut f, r, admin, _, m) = Box::pin(prepared()).await;
    f.policy = f
        .policy
        .with_shared_successors(true)
        .with_agent_budget_deltas(true)
        .with_shared_budget_execution(true);
    let (d, _) = qualify(&f).await;
    let stop = attempts::stop(&f, &d, 220).await;
    let pin = apply_delta(&f, &r, &admin, 25, 230).await;
    let old = attempts::start(&d, &stop);
    let mut obs = old.budget_observation;
    obs.allocated_tokens = pin.effective_ceiling_tokens;
    obs.remaining_tokens = pin.effective_ceiling_tokens - obs.retained_tokens;
    obs.observed_ledger_revision = 231;
    (
        f,
        r,
        admin,
        m,
        SharedBudgetAttemptStartInput {
            web_search: false,
            tool_policy: None,
            start_intent_id: old.start_intent_id,
            assignment_id: old.assignment_id,
            predecessor: old.predecessor,
            execution_budget: pin,
            budget_observation: obs,
        },
    )
}
pub(super) fn evidence(
    d: &SharedBudgetAttemptDelivery,
    state: &str,
    revision: i64,
) -> SharedBudgetAttemptResultInput {
    SharedBudgetAttemptResultInput {
        command_digest: d.command_digest.clone(),
        token: d.token.clone(),
        receipt: SharedBudgetAttemptProcessReceipt {
            version: 3,
            observation_id: format!("{}_obs_{revision}", d.command.command_id),
            command_id: d.command.command_id.clone(),
            command_digest: d.command_digest.clone(),
            assignment_id: d.command.assignment_id.clone(),
            agent_reservation_id: d.command.agent_reservation_id.clone(),
            process_attempt: d.command.process_attempt,
            original_runtime_digest: d.command.original_runtime_digest.clone(),
            budget_revision: d.command.execution_budget.budget_revision,
            budget_digest: d.command.execution_budget.budget_digest.clone(),
            ledger_revision: revision,
            process_digest: Some("d".repeat(64)),
            state: state.into(),
            policy_digest: (state == "qualified").then(|| "e".repeat(64)),
            reason: None,
        },
    }
}
async fn started(
    f: &Fixture,
    m: &MatrixFixture,
    i: SharedBudgetAttemptStartInput,
) -> (SharedBudgetAttemptDelivery, SharedActivityLease) {
    let d = f
        .domain
        .start_shared_budget_attempt(&f.owner.p, &f.policy, i, &m.gateway)
        .await
        .unwrap();
    let a = f
        .domain
        .record_shared_budget_attempt_process(
            &f.owner.p,
            &f.policy,
            &d.command.command_id,
            evidence(&d, "qualified", 240),
        )
        .await
        .unwrap()
        .activity
        .unwrap();
    (d, a)
}
async fn queued(
    f: &Fixture,
    r: &ManagedAgentRequest,
    m: &MatrixFixture,
    a: &SharedActivityLease,
    id: &str,
) -> SharedWorkItem {
    let e = work::message(f, r, id).await;
    let now = {
        let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
        sql_query("SELECT (extract(epoch from clock_timestamp())*1000)::bigint AS now")
            .get_result::<Clock>(&mut db)
            .await
            .unwrap()
            .now
    };
    f.domain
        .route_shared_event(&f.policy, &e, now, &m.gateway)
        .await
        .unwrap();
    f.domain
        .poll_shared_budget_work(&f.owner.p, &f.policy, a.authority.clone(), &m.gateway)
        .await
        .unwrap()
        .unwrap()
}
fn input(a: &SharedActivityLease, w: &SharedWorkItem) -> SharedWorkInput {
    SharedWorkInput {
        authority: a.authority.clone(),
        work_id: w.id.clone(),
        work_digest: allocation_digest(w).unwrap(),
    }
}
async fn usage(
    f: &Fixture,
    d: &SharedBudgetAttemptDelivery,
    w: &SharedWorkItem,
    revision: i64,
    consumed: i64,
    state: &str,
) -> SharedWorkResultUpload {
    let t = f
        .domain
        .recover_shared_work_result(
            &f.owner.p,
            &f.policy,
            &w.id,
            SharedWorkRecoverInput {
                runtime_command_digest: d.command_digest.clone(),
                work_digest: allocation_digest(w).unwrap(),
                observation_id: None,
            },
        )
        .await
        .unwrap();
    let body = (state == "completed").then(|| "Original approved answer".to_string());
    SharedWorkResultUpload {
        work_digest: t.work_digest.clone(),
        token: t.token,
        receipt: SharedWorkReceipt {
            version: 1,
            observation_id: format!("{}_usage_{revision}", w.id),
            work_id: w.id.clone(),
            work_digest: t.work_digest,
            execution_id: w.execution_id.clone(),
            call_id: format!("call_{}", w.id),
            runtime_command_digest: d.command_digest.clone(),
            process_digest: "d".repeat(64),
            ledger_revision: revision,
            state: state.into(),
            known_consumed_tokens: consumed,
            retained_tokens: Some(consumed),
            usage_complete: true,
            body_digest: body.as_ref().map(|v| crate::hash(v)),
            body,
        },
    }
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database"]
async fn stopped_missing_usage_v3_remains_discoverable_without_execution_authority() {
    let (f, request, _, m, i) = Box::pin(fixture()).await;
    let (d, a) = started(&f, &m, i).await;
    let w = queued(&f, &request, &m, &a, "lost_usage_v3").await;
    f.domain
        .acknowledge_shared_budget_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
        .await
        .unwrap();
    f.domain
        .start_current_budget_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
        .await
        .unwrap();
    f.domain
        .record_shared_budget_attempt_process(
            &f.owner.p,
            &f.policy,
            &d.command.command_id,
            evidence(&d, "stopped", 260),
        )
        .await
        .unwrap();
    let recovered = f
        .domain
        .poll_shared_budget_attempt(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .expect("A stopped budget successor still has an undelivered usage receipt");
    assert_eq!(recovered.command.command_id, d.command.command_id);
    assert!(!recovered.execution_allowed);
    assert!(!recovered.cleanup_allowed);
    work::upload_stopped_usage(&f, &w, "d".repeat(64), 250).await;
    assert!(
        f.domain
            .poll_shared_budget_attempt(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .is_none()
    );
}
/// With durable intake off, messages reach Agents by direct routing. Once a
/// budget is applied to an Agent, its plain process, which no budget limits,
/// is given no work; budget processes still are (the tests above), and their
/// work poll holds them to the budget.
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn direct_routing_gives_a_plain_process_no_work_once_a_budget_is_applied() {
    let (mut f, r, admin, _, m) = Box::pin(prepared()).await;
    f.policy = f
        .policy
        .with_shared_successors(true)
        .with_agent_budget_deltas(true)
        .with_shared_budget_execution(true);
    assert!(!f.policy.shared_durable_intake());
    let (d, a) = qualify(&f).await;
    apply_delta(&f, &r, &admin, 25, 230).await;
    let e = work::message(&f, &r, "plain_after_budget").await;
    let now = {
        let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
        sql_query("SELECT (extract(epoch from clock_timestamp())*1000)::bigint AS now")
            .get_result::<Clock>(&mut db)
            .await
            .unwrap()
            .now
    };
    f.domain
        .route_shared_event(&f.policy, &e, now, &m.gateway)
        .await
        .unwrap();
    #[derive(QueryableByName)]
    struct Rows {
        #[diesel(sql_type = BigInt)]
        n: i64,
    }
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    let rows = sql_query(
        "SELECT count(*)::bigint AS n FROM hagency_agent_v1.management_shared_work WHERE runtime_id=$1",
    )
    .bind::<Text, _>(&d.command.command_id)
    .get_result::<Rows>(&mut db)
    .await
    .unwrap()
    .n;
    assert_eq!(rows, 0, "the plain process is given no work");
    assert!(
        f.domain
            .poll_shared_work(&f.owner.p, &f.policy, a.authority.clone(), &m.gateway)
            .await
            .unwrap()
            .is_none()
    );
}
/// A work row's state, and whether it began.
async fn work_state(f: &Fixture, id: &str) -> (String, bool) {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        state: String,
        #[diesel(sql_type = Bool)]
        begun: bool,
    }
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    let row = sql_query(
        "SELECT state,started_at_ms IS NOT NULL AS begun FROM hagency_agent_v1.management_shared_work WHERE id=$1",
    )
    .bind::<Text, _>(id)
    .get_result::<Row>(&mut db)
    .await
    .unwrap();
    (row.state, row.begun)
}
fn plain_and_budget(f: &mut Fixture) {
    f.policy = f
        .policy
        .clone()
        .with_shared_successors(true)
        .with_agent_budget_deltas(true)
        .with_shared_budget_execution(true);
}
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn direct_routing_work_given_before_a_budget_is_not_acknowledged_or_handed_out_again() {
    let (mut f, r, admin, _, m) = Box::pin(prepared()).await;
    plain_and_budget(&mut f);
    assert!(!f.policy.shared_durable_intake());
    let (_, a) = qualify(&f).await;
    // One message begins before the budget is applied; the next is only
    // handed out.
    let begun = work::started(&f, &r, &m, &a, "begun_before_budget").await;
    let given = work::queued(&f, &r, &m, &a, "given_before_budget").await;
    apply_delta(&f, &r, &admin, 25, 230).await;
    assert!(matches!(
        f.domain
            .acknowledge_shared_work(&f.owner.p, &f.policy, input(&a, &given), &m.gateway)
            .await,
        Err(crate::Error::Conflict(
            "shared_work_definitively_not_started"
        ))
    ));
    // What began is left alone: a replay of its start still says it began.
    assert!(
        !f.domain
            .start_current_work(&f.owner.p, &f.policy, input(&a, &begun), &m.gateway)
            .await
            .unwrap()
            .newly_started
    );
    assert!(
        f.domain
            .poll_shared_work(&f.owner.p, &f.policy, a.authority.clone(), &m.gateway)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(work_state(&f, &given.id).await, ("cancelled".into(), false));
    assert_eq!(work_state(&f, &begun.id).await, ("started".into(), true));
}
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn direct_routing_work_accepted_before_a_budget_does_not_start() {
    let (mut f, r, admin, _, m) = Box::pin(prepared()).await;
    plain_and_budget(&mut f);
    let (_, a) = qualify(&f).await;
    let w = work::queued(&f, &r, &m, &a, "accepted_before_budget").await;
    f.domain
        .acknowledge_shared_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
        .await
        .unwrap();
    apply_delta(&f, &r, &admin, 25, 230).await;
    // Unencrypted work starts through its frozen context.
    assert!(!w.encrypted);
    assert!(matches!(
        f.domain
            .start_current_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
            .await,
        Err(crate::Error::Conflict(
            "shared_work_definitively_not_started"
        ))
    ));
    assert_eq!(work_state(&f, &w.id).await, ("acknowledged".into(), false));
    assert!(
        f.domain
            .poll_shared_work(&f.owner.p, &f.policy, a.authority.clone(), &m.gateway)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(work_state(&f, &w.id).await, ("cancelled".into(), false));
}
/// An encrypted message that the v2 work poll bound to a plain process, and
/// acknowledged: (fixture, request, administrator, Matrix, lease, work, room,
/// event).
#[allow(clippy::type_complexity)]
async fn bound_and_acknowledged(
    id: &str,
) -> (
    Fixture,
    ManagedAgentRequest,
    Actor,
    MatrixFixture,
    SharedActivityLease,
    SharedWorkItem,
    String,
    String,
) {
    let (mut f, r, admin, assignment, m) = Box::pin(prepared()).await;
    plain_and_budget(&mut f);
    f.policy = f
        .policy
        .clone()
        .with_shared_durable_intake(true)
        .with_shared_demands(true);
    intake_tests::arm(&f, &assignment, &m).await;
    let (_, a) = qualify(&f).await;
    let room = read_matrix(&f, &r).await.room_id;
    m.states.lock().unwrap().get_mut(&room).unwrap().push(json!({"type":"m.room.encryption","state_key":"","content":{"algorithm":"m.megolm.v1.aes-sha2"}}));
    let mut e = work::message(&f, &r, id).await;
    e.encrypted = true;
    e.body.clear();
    e.mentioned_mxids.clear();
    f.domain
        .route_shared_event(&f.policy, &e, crate::api::now_ms(), &m.gateway)
        .await
        .unwrap();
    f.domain.shared_crypto_confirm(&f.owner.p,serde_json::from_value(json!({"assignmentId":assignment.id,"eventId":e.event_id,"addressed":true,"mentioned":true})).unwrap(),&m.gateway).await.unwrap();
    // The v2 work poll binds the message to the plain process.
    let w = f
        .domain
        .poll_shared_work(&f.owner.p, &f.policy, a.authority.clone(), &m.gateway)
        .await
        .unwrap()
        .unwrap();
    assert!(w.encrypted);
    f.domain
        .acknowledge_shared_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
        .await
        .unwrap();
    (f, r, admin, m, a, w, room, e.event_id)
}
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn a_message_bound_before_a_budget_does_not_start_and_reads_never_started() {
    let (f, r, admin, m, a, w, room, event) =
        Box::pin(bound_and_acknowledged("bound_before_budget")).await;
    apply_delta(&f, &r, &admin, 25, 230).await;
    // Encrypted work starts through the plain start.
    assert!(matches!(
        f.domain
            .start_current_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
            .await,
        Err(crate::Error::Conflict(
            "shared_work_definitively_not_started"
        ))
    ));
    assert!(
        f.domain
            .poll_shared_work(&f.owner.p, &f.policy, a.authority.clone(), &m.gateway)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(work_state(&f, &w.id).await, ("cancelled".into(), false));
    // The room reads that end when it reads the message: not begun.
    let query = serde_json::from_value(json!({"roomId":room})).unwrap();
    let row = f
        .domain
        .shared_approvals(&f.outsider.p, query)
        .await
        .unwrap()["executions"][0]
        .clone();
    assert_eq!(
        (
            &row["eventId"],
            &row["state"],
            &row["reason"],
            &row["endReason"]
        ),
        (
            &json!(event),
            &json!("cancelled"),
            &json!("never_started"),
            &json!("never_started")
        )
    );
    // Its sender may send it again, and nothing says that the Agent stands
    // in the way: a copy goes to the budget's queue, which offers it for a
    // budget process once the plain one has stopped. Nobody else is offered
    // it, and the outcome is known, so nobody is offered a review.
    for (reader, again) in [(&f.outsider.p, true), (&f.owner.p, false)] {
        let query = serde_json::from_value(json!({"roomId":room})).unwrap();
        let row = f.domain.shared_approvals(reader, query).await.unwrap()["executions"][0].clone();
        assert_eq!(
            (
                &row["canSendAgain"],
                row.get("notOfferedBecause"),
                row.get("viewerCanReview")
            ),
            (&json!(again), None, None)
        );
    }
}
/// Ends a work that was never begun, as the period's turn or a stop does,
/// without the other checks of a start finding that first.
pub(super) async fn end_unbegun(f: &Fixture, id: &str) {
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(&format!(
        "ALTER TABLE hagency_agent_v1.management_shared_work DISABLE TRIGGER USER;\
         UPDATE hagency_agent_v1.management_shared_work SET state='cancelled' WHERE id='{id}' AND started_at_ms IS NULL;\
         ALTER TABLE hagency_agent_v1.management_shared_work ENABLE TRIGGER USER"
    ))
    .await
    .unwrap();
    assert_eq!(work_state(f, id).await, ("cancelled".into(), false));
}
/// `newlyStarted: false` answers only a work whose start was recorded. The
/// plain start refuses one that ended before it began, with the code of the
/// context start, rather than answer as if it had begun.
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn the_plain_start_refuses_a_work_that_ended_before_it_began() {
    let (f, _r, _admin, m, a, w, _, _) = Box::pin(bound_and_acknowledged("ended_unbegun")).await;
    end_unbegun(&f, &w.id).await;
    // Encrypted work starts through the plain start.
    assert!(matches!(
        f.domain
            .start_current_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
            .await,
        Err(crate::Error::Conflict("shared_work_not_started"))
    ));
    assert_eq!(work_state(&f, &w.id).await, ("cancelled".into(), false));
}
/// Work whose message's 24 hours are over is given up by the plain start
/// itself, with no work poll before it: the start is refused
/// (`shared_work_not_started`) and the record of that end is kept, though
/// the start's own transaction answers with a refusal.
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn the_plain_start_gives_up_work_past_its_day_and_keeps_the_record() {
    let (f, _r, _admin, m, a, w, _, _) = Box::pin(bound_and_acknowledged("plain_past_day")).await;
    // Made a day and a second ago.
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(&format!(
        "ALTER TABLE hagency_agent_v1.management_shared_work DISABLE TRIGGER USER;\
         UPDATE hagency_agent_v1.management_shared_work SET created_at_ms=(extract(epoch from clock_timestamp())*1000)::bigint-86401000 WHERE id='{}';\
         ALTER TABLE hagency_agent_v1.management_shared_work ENABLE TRIGGER USER",
        w.id
    ))
    .await
    .unwrap();
    // Encrypted work starts through the plain start.
    let late = f
        .domain
        .start_current_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
        .await;
    assert!(
        matches!(late, Err(crate::Error::Conflict("shared_work_not_started"))),
        "{late:?}"
    );
    assert_eq!(work_state(&f, &w.id).await, ("cancelled".into(), false));
    assert_eq!(
        sql_query("SELECT count(*)::bigint AS count FROM hagency_agent_v1.management_shared_work_expiries WHERE work_id=$1 AND cause='day'")
            .bind::<Text, _>(&w.id)
            .get_result::<Count>(&mut db)
            .await
            .unwrap()
            .count,
        1
    );
}
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn a_message_begun_before_a_budget_is_left_alone() {
    let (f, r, admin, m, a, w, _, _) = Box::pin(bound_and_acknowledged("begun_bound")).await;
    assert!(
        f.domain
            .start_current_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
            .await
            .unwrap()
            .newly_started
    );
    apply_delta(&f, &r, &admin, 25, 230).await;
    // Its end is unknown: a replay of its start still says it began, and
    // nothing ends it.
    assert!(
        !f.domain
            .start_current_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
            .await
            .unwrap()
            .newly_started
    );
    assert!(
        f.domain
            .poll_shared_work(&f.owner.p, &f.policy, a.authority.clone(), &m.gateway)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(work_state(&f, &w.id).await, ("started".into(), true));
}
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn budget_execution_v3_original_assignment_applied_head_replay_and_old_routes_refuse() {
    let (f, r, _admin, m, i) = Box::pin(fixture()).await;
    let original = json!(i);
    let (d, a) = started(&f, &m, i.clone()).await;
    assert_eq!(d.command.execution_budget.effective_ceiling_tokens, 125);
    assert_eq!(
        d.command
            .original_runtime_command
            .reserve_command
            .requested_tokens,
        100
    );
    let replay = f
        .domain
        .start_shared_budget_attempt(&f.owner.p, &f.policy, i, &m.gateway)
        .await
        .unwrap();
    assert!(!replay.execution_allowed);
    assert_eq!(replay.command_digest, d.command_digest);
    assert_eq!(original["assignmentId"], d.command.assignment_id);
    assert!(
        f.domain
            .poll_shared_work(&f.owner.p, &f.policy, a.authority.clone(), &m.gateway)
            .await
            .is_err()
    );
    let w = queued(&f, &r, &m, &a, "v3_first").await;
    assert!(
        f.domain
            .shared_work_input_mode(
                &f.owner.p,
                &w.id,
                crate::management_shared_context_types::SharedWorkEvidenceInput {
                    runtime_command_digest: d.command_digest.clone(),
                    work_digest: allocation_digest(&w).unwrap()
                }
            )
            .await
            .is_err()
    );
    f.domain
        .acknowledge_shared_budget_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
        .await
        .unwrap();
    assert!(
        f.domain
            .start_shared_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
            .await
            .is_err()
    );
    assert!(
        f.domain
            .start_current_budget_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
            .await
            .unwrap()
            .newly_started
    );
    assert!(
        !f.domain
            .start_current_budget_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
            .await
            .unwrap()
            .newly_started
    );
}
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn budget_execution_v3_head_change_produces_permanent_exact_no_start_fence() {
    let (f, r, admin, m, i) = Box::pin(fixture()).await;
    let (d, a) = started(&f, &m, i).await;
    let w = queued(&f, &r, &m, &a, "v3_unissued").await;
    f.domain
        .acknowledge_shared_budget_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
        .await
        .unwrap();
    let context = f
        .domain
        .freeze_shared_budget_context(
            &f.owner.p,
            &f.policy,
            &w.id,
            crate::management_shared_context_types::SharedContextInput {
                authority: a.authority.clone(),
                work_digest: allocation_digest(&w).unwrap(),
                version: 3,
            },
            &m.gateway,
        )
        .await
        .unwrap();
    let proof = SharedBudgetWorkRefusalInput {
        runtime_command_digest: d.command_digest.clone(),
        work_digest: allocation_digest(&w).unwrap(),
        input_digest: context.input_digest,
    };
    assert!(
        f.domain
            .refuse_unissued_shared_budget_work(&f.owner.p, &w.id, proof.clone())
            .await
            .is_err()
    );
    let newer = apply_delta(&f, &r, &admin, 10, 250).await;
    assert!(
        f.domain
            .start_current_budget_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
            .await
            .is_err()
    );
    let no = f
        .domain
        .refuse_unissued_shared_budget_work(&f.owner.p, &w.id, proof.clone())
        .await
        .unwrap();
    assert_eq!(no.refusal.current_budget_digest, newer.budget_digest);
    assert_eq!(
        json!(no),
        json!(
            f.domain
                .refuse_unissued_shared_budget_work(&f.owner.p, &w.id, proof.clone())
                .await
                .unwrap()
        )
    );
    let got = f
        .domain
        .recover_shared_budget_work_refusal(&f.owner.p, &w.id, proof.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(json!(got), json!(no));
    let mut wrong = proof;
    wrong.input_digest = "f".repeat(64);
    assert!(
        f.domain
            .recover_shared_budget_work_refusal(&f.owner.p, &w.id, wrong)
            .await
            .is_err()
    );
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    assert!(sql_query("UPDATE hagency_agent_v1.management_shared_work SET state='started',started_at_ms=1,start_epoch=1 WHERE id=$1").bind::<Text,_>(&w.id).execute(&mut db).await.is_err());
    let mut zero = usage(&f, &d, &w, 260, 0, "failed").await;
    zero.receipt.known_consumed_tokens = 1;
    assert!(
        f.domain
            .record_shared_work_result(&f.owner.p, &f.policy, &w.id, zero.clone())
            .await
            .is_err()
    );
    zero.receipt.known_consumed_tokens = 0;
    let settled = f
        .domain
        .record_shared_work_result(&f.owner.p, &f.policy, &w.id, zero)
        .await
        .unwrap();
    assert_eq!(settled.state, "failed");
    assert!(settled.reply_state.is_none());
}

#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn budget_execution_v3_later_head_preserves_issued_usage_reply_and_stop() {
    let (f, r, admin, m, i) = Box::pin(fixture()).await;
    let (d, a) = started(&f, &m, i).await;
    let w = queued(&f, &r, &m, &a, "v3_already_issued").await;
    f.domain
        .acknowledge_shared_budget_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
        .await
        .unwrap();
    f.domain
        .start_current_budget_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
        .await
        .unwrap();
    apply_delta(&f, &r, &admin, 10, 250).await;
    let status = f
        .domain
        .shared_execution_status(&f.outsider.p, &f.policy, &r.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.state, "qualified");
    assert!(!status.work_available);
    assert!(
        f.domain
            .refuse_unissued_shared_budget_work(
                &f.owner.p,
                &w.id,
                SharedBudgetWorkRefusalInput {
                    runtime_command_digest: d.command_digest.clone(),
                    work_digest: allocation_digest(&w).unwrap(),
                    input_digest: w.body_digest.clone(),
                }
            )
            .await
            .is_err()
    );
    let renewed = f
        .domain
        .renew_shared_budget_activity(
            &f.owner.p,
            &f.policy,
            SharedActivityRenewInput {
                authority: a.authority,
                renewal_id: "v3_reply_after_delta".into(),
            },
            &m.gateway,
        )
        .await
        .unwrap();
    assert!(renewed.expires_at_ms > 0);
    let receipt = usage(&f, &d, &w, 260, 137, "completed").await;
    let ack = f
        .domain
        .record_shared_work_result(&f.owner.p, &f.policy, &w.id, receipt)
        .await
        .unwrap();
    assert_eq!(ack.reply_state.as_deref(), Some("pending"));
    let sender = work::sender().await;
    f.domain
        .send_shared_replies(&f.policy, &m.gateway, &sender.matrix, &mut String::new())
        .await
        .unwrap();
    assert_eq!(sender.calls.lock().unwrap().len(), 1);
    let old = f
        .domain
        .agent_budget(&f.outsider.p, &f.policy, &r.id)
        .await
        .unwrap();
    assert_eq!(
        (old.effective_ceiling_tokens, old.known_consumed_tokens),
        (135, 137)
    );
    f.domain
        .record_shared_budget_attempt_process(
            &f.owner.p,
            &f.policy,
            &d.command.command_id,
            evidence(&d, "stopped", 270),
        )
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn budget_execution_v3_fresh_owner_generation_head_and_disabled_guards() {
    let (f, r, admin, m, i) = Box::pin(fixture()).await;
    for actor in [&f.outsider, &admin, &f.coordinator, &f.admin] {
        assert!(
            f.domain
                .start_shared_budget_attempt(&actor.p, &f.policy, i.clone(), &m.gateway)
                .await
                .is_err()
        );
    }
    let mut wrong = f
        .auth
        .authenticate(&f.owner.token, now_ms(), true)
        .await
        .unwrap();
    wrong.device_generation = wrong.device_generation.map(|v| v + 1);
    assert!(
        f.domain
            .start_shared_budget_attempt(&wrong, &f.policy, i.clone(), &m.gateway)
            .await
            .is_err()
    );
    assert!(
        f.domain
            .start_shared_budget_attempt(
                &f.owner.p,
                &f.policy.clone().with_shared_budget_execution(false),
                i.clone(),
                &m.gateway
            )
            .await
            .is_err()
    );
    let mut changed = i.clone();
    changed.execution_budget.applied_receipt_digest = "f".repeat(64);
    assert!(
        f.domain
            .start_shared_budget_attempt(&f.owner.p, &f.policy, changed, &m.gateway)
            .await
            .is_err()
    );
    apply_delta(&f, &r, &admin, 10, 250).await;
    assert!(
        f.domain
            .start_shared_budget_attempt(&f.owner.p, &f.policy, i, &m.gateway)
            .await
            .is_err()
    );
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    assert_eq!(
        sql_query(
            "SELECT count(*) AS count FROM hagency_agent_v1.management_shared_budget_attempts x JOIN hagency_agent_v1.management_shared_assignments a ON a.id=x.assignment_id WHERE a.request_id=$1"
        )
        .bind::<Text, _>(&r.id)
        .get_result::<Count>(&mut db)
        .await
        .unwrap()
        .count,
        0
    );
}

#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn budget_execution_v3_context_exact_input_old_routes_and_http_recovery() {
    use crate::management_shared_context_types::*;
    let (mut f, r, _admin, m, i) = Box::pin(fixture()).await;
    f.policy = f.policy.with_shared_thread_context(true);
    let (d, a) = started(&f, &m, i).await;
    let w = queued(&f, &r, &m, &a, "v3_context").await;
    f.domain
        .acknowledge_shared_budget_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
        .await
        .unwrap();
    let c = f
        .domain
        .freeze_shared_budget_context(
            &f.owner.p,
            &f.policy,
            &w.id,
            SharedContextInput {
                authority: a.authority.clone(),
                work_digest: allocation_digest(&w).unwrap(),
                version: 3,
            },
            &m.gateway,
        )
        .await
        .unwrap();
    assert!(c.context.history.is_empty());
    let svc = service(&f, true);
    let mode=post(&svc,&format!("shared-execution/budget-work/{}/input-mode",w.id),&f.owner.token,
        json!({"runtimeCommandDigest":d.command_digest,"workDigest":allocation_digest(&w).unwrap()}),StatusCode::OK).await;
    assert_eq!(mode["mode"], "thread_context_v1");
    assert!(mode["observedAtMs"].is_i64());
    assert!(
        f.domain
            .start_shared_budget_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
            .await
            .is_err()
    );
    let mut start = SharedContextStartInput {
        authority: a.authority.clone(),
        work_digest: allocation_digest(&w).unwrap(),
        context_digest: c.context_digest,
        input_digest: c.input_digest,
    };
    let good = start.clone();
    start.input_digest = "f".repeat(64);
    assert!(
        f.domain
            .start_shared_budget_context_work(&f.owner.p, &f.policy, &w.id, start, &m.gateway)
            .await
            .is_err()
    );
    assert!(
        f.domain
            .start_shared_budget_context_work(&f.owner.p, &f.policy, &w.id, good, &m.gateway)
            .await
            .unwrap()
            .start
            .newly_started
    );
    f.policy = f.policy.with_shared_budget_execution(false);
    let svc = service(&f, true);
    let recovered = post(
        &svc,
        &format!(
            "shared-execution/budget-attempts/{}/recover",
            d.command.command_id
        ),
        &f.owner.token,
        json!({"commandDigest":d.command_digest,"observationId":null}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(recovered["delivery"]["command"]["version"], 3);
    assert_eq!(recovered["delivery"]["executionAllowed"], false);
}
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn budget_execution_v3_observe_first_poll_then_original_execute_promotes_once() {
    let (f, _r, _admin, m, i) = Box::pin(fixture()).await;
    let d = f
        .domain
        .start_shared_budget_attempt(&f.owner.p, &f.policy, i.clone(), &m.gateway)
        .await
        .unwrap();
    let recovered = f
        .domain
        .start_shared_budget_attempt(&f.owner.p, &f.policy, i, &m.gateway)
        .await
        .unwrap();
    let mut observed = evidence(&d, "qualified", 240);
    observed.token = recovered.token;
    let a = f
        .domain
        .record_shared_budget_attempt_process(
            &f.owner.p,
            &f.policy,
            &d.command.command_id,
            observed,
        )
        .await
        .unwrap();
    assert_eq!(a.state, "issued");
    assert!(a.activity.is_none());
    let poll = f
        .domain
        .poll_shared_budget_attempt(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .unwrap();
    assert!(!poll.execution_allowed);
    let a = f
        .domain
        .record_shared_budget_attempt_process(
            &f.owner.p,
            &f.policy,
            &d.command.command_id,
            evidence(&d, "qualified", 240),
        )
        .await
        .unwrap();
    assert!(a.activity.is_some());
    let disabled = f.policy.clone().with_shared_budget_execution(false);
    let history = f
        .domain
        .recover_shared_budget_attempt(
            &f.owner.p,
            &disabled,
            &d.command.command_id,
            crate::management_agent_runtime_types::ManagedRuntimeRecoverInput {
                command_digest: d.command_digest.clone(),
                observation_id: None,
            },
        )
        .await
        .unwrap();
    let mut stopped = evidence(&d, "stopped", 241);
    stopped.token = history.token;
    f.domain
        .record_shared_budget_attempt_process(&f.owner.p, &disabled, &d.command.command_id, stopped)
        .await
        .unwrap();
    let old = f
        .domain
        .record_shared_budget_attempt_process(
            &f.owner.p,
            &f.policy,
            &d.command.command_id,
            evidence(&d, "qualified", 240),
        )
        .await
        .unwrap();
    assert_eq!(old.state, "stopped");
    assert!(old.activity.is_none());
}

#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn budget_execution_v3_original_block_reassessment_fifo_same_event_and_lost_start() {
    use crate::management_shared_demand_types::*;
    let (mut f, r, admin, a, m) = Box::pin(prepared()).await;
    f.policy = f
        .policy
        .with_shared_successors(true)
        .with_shared_durable_intake(true)
        .with_shared_demands(true)
        .with_agent_budget_deltas(true)
        .with_shared_budget_execution(true);
    intake_tests::arm(&f, &a, &m).await;
    let (original, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &original, 220).await;
    let e = work::message(&f, &r, "original_blocked_event").await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute("SELECT pg_sleep(0.002)").await.unwrap();
    let now = sql_query("SELECT (extract(epoch from clock_timestamp())*1000)::bigint AS now")
        .get_result::<Clock>(&mut db)
        .await
        .unwrap()
        .now;
    f.domain
        .route_shared_event(&f.policy, &e, now, &m.gateway)
        .await
        .unwrap();
    let old = f
        .domain
        .poll_shared_demand(
            &f.owner.p,
            &f.policy,
            crate::management_shared_demand_types::SharedDemandPollInput::default(),
        )
        .await
        .unwrap()
        .demand
        .unwrap();
    let mut old_start = attempts::start(&original, &stopped);
    old_start.budget_observation.retained_tokens = 100;
    old_start.budget_observation.remaining_tokens = 0;
    let original_block_input = SharedDemandBlockInput {
        demand_digest: old.demand_digest.clone(),
        expected_control_revision: old.offer.control_revision,
        reason: "budget_blocked".into(),
        budget: Some(old_start.budget_observation.clone()),
        retries: false,
        reoffers: false,
    };
    let original_block_payload = serde_json::to_string(&original_block_input).unwrap();
    let original_block_digest = crate::hash(&original_block_payload);
    let canonical_block_digest = allocation_digest(&original_block_input).unwrap();
    assert_ne!(
        original_block_digest, canonical_block_digest,
        "v2 stored struct order must exercise the native canonical-proof mismatch"
    );
    f.domain
        .block_shared_demand(&f.owner.p, &old.offer.demand_id, original_block_input)
        .await
        .unwrap();
    // Recreate the deployed v25 validator around a retained v2 block. Upgrade
    // through DomainStore::open, including rollback and a second idempotent open.
    let legacy_schema =
        include_str!("../migrations/domain/2026-11-19-000123_management_shared_budget/up.sql");
    let legacy_validator = legacy_schema
        .split("CREATE FUNCTION hagency_agent_v1.validate_shared_budget_demand()")
        .nth(1)
        .unwrap()
        .split("CREATE TRIGGER validate_shared_budget_demand_head")
        .next()
        .unwrap();
    db.batch_execute(&format!("CREATE OR REPLACE FUNCTION hagency_agent_v1.validate_shared_budget_demand(){legacy_validator}")).await.unwrap();
    db.batch_execute(include_str!("management_shared_claude_down.sql"))
        .await
        .unwrap();
    db.batch_execute(include_str!("management_shared_context_v2_down.sql"))
        .await
        .unwrap();
    db.batch_execute(include_str!("management_publication_first_down.sql"))
        .await
        .unwrap();
    db.batch_execute(include_str!("management_agent_periods_down.sql"))
        .await
        .unwrap();
    db.batch_execute("DROP FUNCTION hagency_agent_v1.canonical_shared_block_json(jsonb); ALTER TABLE hagency_agent_v1.management_deployment DROP CONSTRAINT management_deployment_version_check; DROP TABLE IF EXISTS public.__diesel_schema_migrations; UPDATE hagency_agent_v1.management_deployment SET version=25; ALTER TABLE hagency_agent_v1.management_deployment ADD CONSTRAINT management_deployment_version_check CHECK(version=25)").await.unwrap();
    db.batch_execute("CREATE FUNCTION hagency_agent_v1.canonical_shared_block_json(jsonb) RETURNS text LANGUAGE sql AS 'SELECT ''migration_collision''' ").await.unwrap();
    assert!(
        DomainStore::open(&f.url, "example.test", "_hagency_test_")
            .await
            .is_err()
    );
    #[derive(QueryableByName)]
    struct SchemaVersion {
        #[diesel(sql_type=BigInt)]
        version: i64,
    }
    assert_eq!(
        sql_query("SELECT version::bigint AS version FROM hagency_agent_v1.management_deployment")
            .get_result::<SchemaVersion>(&mut db)
            .await
            .unwrap()
            .version,
        25
    );
    db.batch_execute("DROP FUNCTION hagency_agent_v1.canonical_shared_block_json(jsonb)")
        .await
        .unwrap();
    for _ in 0..2 {
        f.domain = DomainStore::open(&f.url, "example.test", "_hagency_test_")
            .await
            .unwrap();
    }
    assert_eq!(
        sql_query("SELECT version::bigint AS version FROM hagency_agent_v1.management_deployment")
            .get_result::<SchemaVersion>(&mut db)
            .await
            .unwrap()
            .version,
        36
    );
    let pin = apply_delta(&f, &r, &admin, 25, 230).await;
    let offered = f
        .domain
        .poll_shared_budget_demand(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .demand
        .unwrap();
    assert_eq!(json!(offered.offer), json!(old.offer));
    assert_eq!(
        offered.original_block.as_ref().unwrap().reason,
        "budget_blocked"
    );
    assert_eq!(offered.execution_budget, pin);
    assert_eq!(
        offered.original_block.as_ref().unwrap().payload_digest,
        canonical_block_digest,
        "the actual database projection must match native's canonical original-block proof"
    );
    let mut budget = old_start.budget_observation;
    budget.observed_ledger_revision = 231;
    budget.allocated_tokens = 125;
    budget.remaining_tokens = 25;
    let input = SharedBudgetDemandStartInput {
        demand_digest: offered.demand_digest.clone(),
        expected_control_revision: offered.offer.control_revision,
        original_block: offered.original_block.clone(),
        start: SharedBudgetAttemptStartInput {
            web_search: false,
            tool_policy: None,
            start_intent_id: old_start.start_intent_id,
            assignment_id: a.id.clone(),
            predecessor: old_start.predecessor,
            execution_budget: pin,
            budget_observation: budget,
        },
    };
    let d = f
        .domain
        .start_shared_budget_demand(
            &f.owner.p,
            &f.policy,
            &offered.offer.demand_id,
            input.clone(),
            &m.gateway,
        )
        .await
        .unwrap();
    // The original v3 execute ticket can read the exact next session route;
    // this neither qualifies its process nor promotes the retained work.
    let route_input = crate::management_shared_session_types::SharedSessionRouteInput {
        command_digest: d.command_digest.clone(),
        token: d.token.clone(),
    };
    let route = f
        .domain
        .shared_native_session_route(
            &f.owner.p,
            &f.policy,
            &d.command.command_id,
            route_input.clone(),
            &m.gateway,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(route.event_id, offered.offer.event_id);
    assert_eq!(route.runtime_command_digest, d.command_digest);
    let disabled = f.policy.clone().with_shared_budget_execution(false);
    #[derive(QueryableByName)]
    struct RetainedOriginalBlock {
        #[diesel(sql_type=Text)]
        payload: String,
    }
    let retained = sql_query("SELECT payload FROM hagency_agent_v1.management_shared_demand_blocks WHERE demand_id=$1 AND digest=$2")
        .bind::<Text,_>(&old.offer.demand_id).bind::<Text,_>(&original_block_digest)
        .get_result::<RetainedOriginalBlock>(&mut db).await.unwrap();
    assert_eq!(
        retained.payload, original_block_payload,
        "reassessment retains the original bytes and storage digest"
    );
    let replay = f
        .domain
        .start_shared_budget_demand(
            &f.owner.p,
            &disabled,
            &offered.offer.demand_id,
            input,
            &m.gateway,
        )
        .await
        .unwrap();
    assert_eq!(replay.command_digest, d.command_digest);
    assert!(!replay.execution_allowed);
    assert!(
        f.domain
            .shared_native_session_route(
                &f.owner.p,
                &f.policy,
                &d.command.command_id,
                crate::management_shared_session_types::SharedSessionRouteInput {
                    command_digest: replay.command_digest.clone(),
                    token: replay.token.clone(),
                },
                &m.gateway
            )
            .await
            .is_err()
    );
    assert!(
        f.domain
            .shared_native_session_route(
                &f.owner.p,
                &disabled,
                &d.command.command_id,
                route_input,
                &m.gateway
            )
            .await
            .is_err()
    );
    let activity = f
        .domain
        .record_shared_budget_attempt_process(
            &f.owner.p,
            &f.policy,
            &d.command.command_id,
            evidence(&d, "qualified", 240),
        )
        .await
        .unwrap()
        .activity
        .unwrap();
    let work = f
        .domain
        .poll_shared_budget_work(
            &f.owner.p,
            &f.policy,
            activity.authority.clone(),
            &m.gateway,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(work.event_id, e.event_id);
    assert_eq!(work.created_at_ms, now);
    let b = f
        .domain
        .shared_budget_demand_work_binding(
            &f.owner.p,
            &work.id,
            SharedDemandWorkInput {
                runtime_command_digest: d.command_digest,
                work_digest: allocation_digest(&work).unwrap(),
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(b.demand_digest, old.demand_digest);
    let s = f
        .domain
        .recover_shared_budget_demand(
            &f.owner.p,
            &old.offer.demand_id,
            SharedDemandRecoverInput {
                demand_digest: old.demand_digest,
                retries: true,
                reoffers: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(s.state, "bound");
    let old_block=sql_query("SELECT count(*) AS count FROM hagency_agent_v1.management_shared_demand_blocks WHERE demand_id=$1").bind::<Text,_>(&old.offer.demand_id).get_result::<Count>(&mut db).await.unwrap();
    assert_eq!(old_block.count, 1);
}

/// A first start of a message that the earlier protocol blocked on
/// allowance, saved by its executor and never made, is refused, and nothing
/// starts. The route answers the budget first: once a budget is applied to
/// the Agent, every start of that protocol is refused
/// (`shared_budget_execution_required`) before the message's state is read;
/// without one, the message no longer waits (`shared_demand_not_current`).
/// A host relies on that order (Hagency Desktop #280).
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn a_saved_start_of_a_message_blocked_on_allowance_is_refused_budget_first() {
    use crate::management_shared_demand_types::*;
    let (mut f, r, admin, a, m) = Box::pin(prepared()).await;
    f.policy = f
        .policy
        .with_shared_successors(true)
        .with_shared_durable_intake(true)
        .with_shared_demands(true)
        .with_agent_budget_deltas(true)
        .with_shared_budget_execution(true);
    intake_tests::arm(&f, &a, &m).await;
    let (original, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &original, 220).await;
    retain_event(&f, &r, &m, "blocked_saved_start").await;
    let offered = f
        .domain
        .poll_shared_demand(&f.owner.p, &f.policy, SharedDemandPollInput::default())
        .await
        .unwrap()
        .demand
        .unwrap();
    assert_eq!(offered.offer.event_id, "$blocked_saved_start");
    let mut start = attempts::start(&original, &stopped);
    start.budget_observation.retained_tokens = 100;
    start.budget_observation.remaining_tokens = 0;
    f.domain
        .block_shared_demand(
            &f.owner.p,
            &offered.offer.demand_id,
            SharedDemandBlockInput {
                demand_digest: offered.demand_digest.clone(),
                expected_control_revision: offered.offer.control_revision,
                reason: "budget_blocked".into(),
                budget: Some(start.budget_observation.clone()),
                retries: false,
                reoffers: false,
            },
        )
        .await
        .unwrap();
    // The start the executor saved before it blocked the message.
    let saved = SharedDemandStartInput {
        demand_digest: offered.demand_digest.clone(),
        expected_control_revision: offered.offer.control_revision,
        start,
        retry: None,
        reoffers: false,
    };
    let refusal = async || match f
        .domain
        .start_shared_demand(
            &f.owner.p,
            &f.policy,
            &offered.offer.demand_id,
            saved.clone(),
            &m.gateway,
        )
        .await
    {
        Err(crate::Error::Conflict(code)) => code,
        other => panic!("{other:?}"),
    };
    assert_eq!(refusal().await, "shared_demand_not_current");
    apply_delta(&f, &r, &admin, 25, 230).await;
    assert_eq!(refusal().await, "shared_budget_execution_required");
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    assert!(sql_query("SELECT NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demand_starts WHERE demand_id=$1) AS matched")
        .bind::<Text, _>(&offered.offer.demand_id)
        .get_result::<Check>(&mut db)
        .await
        .unwrap()
        .matched, "nothing started");
}
async fn running(f: &mut Fixture, m: &MatrixFixture, id: &str) {
    f.policy = f
        .policy
        .clone()
        .with_shared_durable_intake(true)
        .with_shared_demands(true);
    f.domain
        .change_shared_run_control(
            &f.outsider.p,
            &f.policy,
            id,
            intake_tests::change("budget_run", 1, "running"),
            &m.gateway,
        )
        .await
        .unwrap();
}
async fn retain_event(f: &Fixture, r: &ManagedAgentRequest, m: &MatrixFixture, id: &str) -> i64 {
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute("SELECT pg_sleep(0.002)").await.unwrap();
    let now = sql_query("SELECT (extract(epoch from clock_timestamp())*1000)::bigint AS now")
        .get_result::<Clock>(&mut db)
        .await
        .unwrap()
        .now;
    f.domain
        .route_shared_event(&f.policy, &work::message(f, r, id).await, now, &m.gateway)
        .await
        .unwrap();
    now
}
async fn offered(f: &Fixture) -> SharedBudgetDemandStatus {
    f.domain
        .poll_shared_budget_demand(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .demand
        .unwrap()
}
fn demand_input(
    d: &SharedBudgetDemandStatus,
    start: SharedBudgetAttemptStartInput,
) -> SharedBudgetDemandStartInput {
    SharedBudgetDemandStartInput {
        demand_digest: d.demand_digest.clone(),
        expected_control_revision: d.offer.control_revision,
        original_block: d.original_block.clone(),
        start,
    }
}
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn current_budget_block_is_visible_until_a_new_revision_is_applied() {
    let (mut f, r, admin, m, i) = Box::pin(fixture()).await;
    running(&mut f, &m, &i.assignment_id).await;
    retain_event(&f, &r, &m, "blocked_chat").await;
    let d = offered(&f).await;
    let mut budget = i.budget_observation;
    budget.known_consumed_tokens = budget.allocated_tokens;
    budget.retained_tokens = budget.allocated_tokens;
    budget.remaining_tokens = 0;
    budget.usage_complete = false;
    f.domain
        .block_shared_budget_demand(
            &f.owner.p,
            &d.offer.demand_id,
            SharedBudgetDemandBlockInput {
                demand_digest: d.demand_digest,
                expected_control_revision: d.offer.control_revision,
                original_block: d.original_block,
                execution_budget: d.execution_budget,
                reason: "budget_blocked".into(),
                budget: Some(budget),
            },
        )
        .await
        .unwrap();
    let room = work::message(&f, &r, "scope").await.room_id;
    for n in 0..16 {
        retain_event(&f, &r, &m, &format!("later_chat_{n}")).await;
    }
    let query = || {
        serde_json::from_value(json!({"roomId":room,"executionThread":"$blocked_chat"})).unwrap()
    };
    let read = f
        .domain
        .shared_approvals(&f.outsider.p, query())
        .await
        .unwrap();
    assert_eq!(read["executions"].as_array().unwrap().len(), 1);
    assert_eq!(read["executions"][0]["state"], "blocked");
    assert_eq!(read["executions"][0]["reason"], "budget_blocked");
    assert_eq!(read["executions"][0]["budgetState"], "exhausted");
    let hidden = f
        .domain
        .shared_approvals(&f.admin.p, query())
        .await
        .unwrap();
    assert_eq!(hidden["executions"], json!([]));
    apply_delta(&f, &r, &admin, 25, 250).await;
    let restored = f
        .domain
        .shared_approvals(&f.outsider.p, query())
        .await
        .unwrap();
    assert_eq!(restored["executions"][0]["state"], "pending");
    assert!(restored["executions"][0]["reason"].is_null());
    assert!(restored["executions"][0].get("budgetState").is_none());
}

/// A message blocked on allowance under an applied budget, once its time is
/// over, is not offered again while that budget is the one applied: a copy
/// would wait for the same allowance and end the same way a day later. Its
/// sender reads that its allowance is spent. A budget applied since lifts
/// that.
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn an_allowance_block_is_offered_again_only_under_a_new_budget() {
    let (mut f, r, admin, m, i) = Box::pin(fixture()).await;
    running(&mut f, &m, &i.assignment_id).await;
    retain_event(&f, &r, &m, "allowance_ended").await;
    let d = offered(&f).await;
    let mut budget = i.budget_observation;
    budget.known_consumed_tokens = budget.allocated_tokens;
    budget.retained_tokens = budget.allocated_tokens;
    budget.remaining_tokens = 0;
    budget.usage_complete = false;
    f.domain
        .block_shared_budget_demand(
            &f.owner.p,
            &d.offer.demand_id,
            SharedBudgetDemandBlockInput {
                demand_digest: d.demand_digest,
                expected_control_revision: d.offer.control_revision,
                original_block: d.original_block,
                execution_budget: d.execution_budget,
                reason: "budget_blocked".into(),
                budget: Some(budget),
            },
        )
        .await
        .unwrap();
    // Its 24 hours end a millisecond after it arrived; it is read a claim
    // window after that.
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(&format!(
        "ALTER TABLE hagency_agent_v1.management_shared_intake DISABLE TRIGGER USER;\
         UPDATE hagency_agent_v1.management_shared_intake SET expires_at_ms=received_at_ms+1 WHERE assignment_id='{id}' AND event_id='$allowance_ended';\
         ALTER TABLE hagency_agent_v1.management_shared_intake ENABLE TRIGGER USER",
        id = i.assignment_id
    ))
    .await
    .unwrap();
    let late = sql_query("SELECT (extract(epoch from clock_timestamp())*1000)::bigint AS now")
        .get_result::<Clock>(&mut db)
        .await
        .unwrap()
        .now
        + crate::identity::CLAIM_WINDOW_MS
        + 1_000;
    let room = work::message(&f, &r, "scope").await.room_id;
    let read = async || {
        let query = serde_json::from_value(json!({"roomId": room})).unwrap();
        f.domain.set_management_test_clock(late).await.unwrap();
        let read = f.domain.shared_approvals(&f.outsider.p, query).await;
        f.domain.reset_management_test_clock().await.unwrap();
        let row = read.unwrap()["executions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["eventId"] == "$allowance_ended")
            .cloned()
            .unwrap();
        json!([
            row["state"],
            row["endReason"],
            row["canSendAgain"],
            row["notOfferedBecause"]
        ])
    };
    assert_eq!(
        read().await,
        json!([
            "expired",
            "event_expired",
            false,
            "allowance_spent_no_period"
        ]),
        "not under the budget that blocked it; this Agent has no periods"
    );
    apply_delta(&f, &r, &admin, 25, 250).await;
    assert_eq!(
        read().await,
        json!(["expired", "event_expired", true, null]),
        "under a budget applied since"
    );
}

#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn budget_execution_v3_idle_promotion_fifo_never_creates_second_start() {
    use crate::management_shared_demand_types::*;
    let (mut f, r, _, m, i) = Box::pin(fixture()).await;
    running(&mut f, &m, &i.assignment_id).await;
    let (d, a) = started(&f, &m, i).await;
    let first = retain_event(&f, &r, &m, "budget_idle_first").await;
    retain_event(&f, &r, &m, "budget_idle_second").await;
    let offer = offered(&f).await;
    assert_eq!(offer.offer.event_id, "$budget_idle_first");
    for _ in 0..2 {
        let w = f
            .domain
            .poll_shared_budget_work(&f.owner.p, &f.policy, a.authority.clone(), &m.gateway)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (w.event_id.as_str(), w.created_at_ms),
            ("$budget_idle_first", first)
        );
        let b = f
            .domain
            .shared_budget_demand_work_binding(
                &f.owner.p,
                &w.id,
                SharedDemandWorkInput {
                    runtime_command_digest: d.command_digest.clone(),
                    work_digest: allocation_digest(&w).unwrap(),
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(b.demand_digest, offer.demand_digest);
    }
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    assert_eq!(
        sql_query(
            "SELECT count(*) AS count FROM hagency_agent_v1.management_shared_budget_demand_starts"
        )
        .get_result::<Count>(&mut db)
        .await
        .unwrap()
        .count,
        0
    );
    assert_eq!(sql_query("SELECT count(*) AS count FROM hagency_agent_v1.management_shared_work WHERE runtime_id=$1").bind::<Text,_>(&d.command.command_id).get_result::<Count>(&mut db).await.unwrap().count,1);
}
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn budget_execution_v3_stop_run_aba_retains_original_event_and_rejects_old_offer() {
    use crate::management_shared_demand_types::*;
    let (mut f, r, _, m, i) = Box::pin(fixture()).await;
    running(&mut f, &m, &i.assignment_id).await;
    retain_event(&f, &r, &m, "budget_before_stop").await;
    let old = offered(&f).await;
    let original = demand_input(&old, i.clone());
    let paused = f
        .domain
        .change_shared_run_control(
            &f.outsider.p,
            &f.policy,
            &i.assignment_id,
            intake_tests::change("budget_stop", 2, "paused"),
            &m.gateway,
        )
        .await
        .unwrap();
    f.domain
        .change_shared_run_control(
            &f.outsider.p,
            &f.policy,
            &i.assignment_id,
            intake_tests::change("budget_run_again", paused.applied_revision, "running"),
            &m.gateway,
        )
        .await
        .unwrap();
    assert!(
        f.domain
            .start_shared_budget_demand(
                &f.owner.p,
                &f.policy,
                &old.offer.demand_id,
                original,
                &m.gateway
            )
            .await
            .is_err()
    );
    let history = f
        .domain
        .recover_shared_budget_demand(
            &f.owner.p,
            &old.offer.demand_id,
            SharedDemandRecoverInput {
                demand_digest: old.demand_digest.clone(),
                retries: true,
                reoffers: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(history.state, "cancelled");
    assert_eq!(history.offer.event_id, old.offer.event_id);
    assert!(
        f.domain
            .poll_shared_budget_demand(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .demand
            .is_none()
    );
    retain_event(&f, &r, &m, "budget_after_run").await;
    let next = offered(&f).await;
    assert_ne!(next.offer.demand_id, old.offer.demand_id);
    assert_eq!(next.offer.control_revision, 4);
    f.domain
        .start_shared_budget_demand(
            &f.owner.p,
            &f.policy,
            &next.offer.demand_id,
            demand_input(&next, i),
            &m.gateway,
        )
        .await
        .unwrap();
}
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn budget_execution_v3_unrelated_head_advance_retains_terminal_original_offer() {
    use crate::management_shared_demand_types::*;
    let (mut f, r, _, m, i) = Box::pin(fixture()).await;
    running(&mut f, &m, &i.assignment_id).await;
    retain_event(&f, &r, &m, "budget_original_head").await;
    let old = offered(&f).await;
    let mut independent = i.clone();
    independent.start_intent_id = "manual_new_head".into();
    let (d, _) = started(&f, &m, independent).await;
    f.domain
        .record_shared_budget_attempt_process(
            &f.owner.p,
            &f.policy,
            &d.command.command_id,
            evidence(&d, "stopped", 250),
        )
        .await
        .unwrap();
    assert!(
        f.domain
            .poll_shared_budget_demand(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .demand
            .is_none()
    );
    let saved = f
        .domain
        .recover_shared_budget_demand(
            &f.owner.p,
            &old.offer.demand_id,
            SharedDemandRecoverInput {
                demand_digest: old.demand_digest.clone(),
                retries: true,
                reoffers: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(saved.state, "head_changed");
    assert_eq!(json!(saved.offer), json!(old.offer));
    assert!(
        f.domain
            .start_shared_budget_demand(
                &f.owner.p,
                &f.policy,
                &old.offer.demand_id,
                demand_input(&old, i),
                &m.gateway
            )
            .await
            .is_err()
    );
    // Its sender reads that it ended without a turn, and may send it again.
    let room = work::message(&f, &r, "scope").await.room_id;
    for (reader, again) in [(&f.outsider.p, true), (&f.owner.p, false)] {
        assert_eq!(
            status_of(&f, &room, reader, "$budget_original_head").await,
            json!(["blocked", "head_changed", "head_changed", again])
        );
    }
}

const END_WAITS_UP: &str =
    include_str!("../migrations/domain/2026-11-29-000162_end_waits_of_fenced_reservations/up.sql");
const END_WAITS_DOWN: &str = include_str!(
    "../migrations/domain/2026-11-29-000162_end_waits_of_fenced_reservations/down.sql"
);
// Migration 000164's rule for the records of work given up, which 000162
// re-creates in its own form: put back after each run of 000162, as the
// tests after this one expect it, whichever they are (the CI runs every
// fourth test in a database of its own).
const WORK_CAUSE_UP: &str =
    include_str!("../migrations/domain/2026-11-30-000164_work_given_up_at_its_period/up.sql");
/// The state and reason the intake of `event` holds.
async fn intake_end(db: &mut AsyncPgConnection, assignment: &str, event: &str) -> String {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        state: String,
    }
    sql_query("SELECT state||'/'||coalesce(reason,'') AS state FROM hagency_agent_v1.management_shared_intake WHERE assignment_id=$1 AND event_id=$2")
        .bind::<Text, _>(assignment)
        .bind::<Text, _>(event)
        .get_result::<Row>(db)
        .await
        .unwrap()
        .state
}
/// Gives the intake of `event` the state `state` and reason `reason`, past
/// the rule that keeps an intake's end, as an older server could leave it.
async fn rewrite_intake(
    db: &mut AsyncPgConnection,
    assignment: &str,
    event: &str,
    state: &str,
    reason: Option<&str>,
) {
    db.batch_execute("ALTER TABLE hagency_agent_v1.management_shared_intake DISABLE TRIGGER USER")
        .await
        .unwrap();
    sql_query("UPDATE hagency_agent_v1.management_shared_intake SET state=$3,reason=$4 WHERE assignment_id=$1 AND event_id=$2")
        .bind::<Text, _>(assignment)
        .bind::<Text, _>(event)
        .bind::<Text, _>(state)
        .bind::<diesel::sql_types::Nullable<Text>, _>(reason)
        .execute(db)
        .await
        .unwrap();
    db.batch_execute("ALTER TABLE hagency_agent_v1.management_shared_intake ENABLE TRIGGER USER")
        .await
        .unwrap();
}

/// The budget queue's record allows an end, `cancelled`, that no server
/// writes and an intake has no reason for. Such an end is not copied onto
/// the intake, neither by migration 000162 nor by a poll, so it fails
/// neither: the intake is left as it is.
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn a_budget_end_an_intake_has_no_reason_for_is_left_off_it() {
    use crate::management_shared_intake_types::SharedIntakeQuery;
    let (mut f, r, _, m, i) = Box::pin(fixture()).await;
    running(&mut f, &m, &i.assignment_id).await;
    retain_event(&f, &r, &m, "budget_cancelled").await;
    let offer = offered(&f).await;
    assert_eq!(offer.offer.event_id, "$budget_cancelled");
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    let payload =
        serde_json::to_string(&json!({"demandDigest":offer.demand_digest,"reason":"cancelled"}))
            .unwrap();
    sql_query("INSERT INTO hagency_agent_v1.management_shared_budget_demand_terminals VALUES($1,'cancelled',$2,$3)")
        .bind::<Text, _>(&offer.offer.demand_id)
        .bind::<Text, _>(&payload)
        .bind::<Text, _>(crate::hash(&payload))
        .execute(&mut db)
        .await
        .unwrap();
    db.batch_execute(END_WAITS_UP).await.unwrap();
    db.batch_execute(WORK_CAUSE_UP).await.unwrap();
    f.domain
        .shared_intake_history(
            &f.outsider.p,
            &i.assignment_id,
            SharedIntakeQuery { after: None },
        )
        .await
        .unwrap();
    assert_eq!(
        intake_end(&mut db, &i.assignment_id, "$budget_cancelled").await,
        "pending/"
    );
}

/// A message has one end, its first. The budget queue ends a message (its
/// head process was replaced) and records that end on its intake as well, so
/// that a later fence or the end of its time, each of which changes only a
/// message that still waits, leaves it as it is. Its status reads that end
/// throughout. So does the status of one an older server left waiting with
/// that end: the fence's rule passes over it, the next poll records the
/// queue's end rather than the expiry, and migration 000162 gives it the
/// queue's end rather than the fence's. And of one whose intake an older
/// server ended again later.
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn a_budget_end_stands_over_a_later_fence_and_expiry() {
    use crate::management_shared_intake_types::SharedIntakeQuery;
    let (mut f, r, _, m, i) = Box::pin(fixture()).await;
    running(&mut f, &m, &i.assignment_id).await;
    retain_event(&f, &r, &m, "first_end").await;
    offered(&f).await;
    let mut independent = i.clone();
    independent.start_intent_id = "first_end_new_head".into();
    let (d, _) = started(&f, &m, independent).await;
    f.domain
        .record_shared_budget_attempt_process(
            &f.owner.p,
            &f.policy,
            &d.command.command_id,
            evidence(&d, "stopped", 250),
        )
        .await
        .unwrap();
    f.domain
        .poll_shared_budget_demand(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap();
    let (a, event) = (i.assignment_id.as_str(), "$first_end");
    let room = work::message(&f, &r, "scope").await.room_id;
    let ended = |again: bool| json!(["blocked", "head_changed", "head_changed", again]);
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    assert_eq!(intake_end(&mut db, a, event).await, "blocked/head_changed");
    assert_eq!(
        status_of(&f, &room, &f.outsider.p, event).await,
        ended(true)
    );
    // As an older server left it: ended in the queue, waiting in its intake.
    rewrite_intake(&mut db, a, event, "pending", None).await;
    assert_eq!(
        status_of(&f, &room, &f.outsider.p, event).await,
        ended(true)
    );
    // Its reservation is fenced for good.
    sql_query(
        "UPDATE hagency_agent_v1.management_agent_intents SET state='fenced' WHERE request_id=$1",
    )
    .bind::<Text, _>(&r.id)
    .execute(&mut db)
    .await
    .unwrap();
    assert_eq!(intake_end(&mut db, a, event).await, "pending/");
    assert_eq!(
        status_of(&f, &room, &f.outsider.p, event).await,
        ended(false)
    );
    // Its time is over.
    f.domain
        .set_management_test_clock(crate::api::now_ms() + 86_400_000 + 60_000)
        .await
        .unwrap();
    let late = status_of(&f, &room, &f.outsider.p, event).await;
    let history = f
        .domain
        .shared_intake_history(&f.outsider.p, a, SharedIntakeQuery { after: None })
        .await;
    f.domain.reset_management_test_clock().await.unwrap();
    assert_eq!(late, ended(false));
    let item = history
        .unwrap()
        .items
        .into_iter()
        .find(|x| x.event_id == event)
        .unwrap();
    assert_eq!(
        (item.state.as_str(), item.reason.as_deref()),
        ("blocked", Some("head_changed")),
        "the poll records the queue's end"
    );
    assert_eq!(intake_end(&mut db, a, event).await, "blocked/head_changed");
    // Ended again by an older server, after the queue had ended it.
    rewrite_intake(&mut db, a, event, "cancelled", Some("explicit_stop")).await;
    assert_eq!(
        status_of(&f, &room, &f.outsider.p, event).await,
        ended(false)
    );
    // Left waiting, the migration gives it the queue's end, though its
    // reservation is fenced; and runs again.
    rewrite_intake(&mut db, a, event, "pending", None).await;
    db.batch_execute(END_WAITS_DOWN).await.unwrap();
    db.batch_execute(END_WAITS_UP).await.unwrap();
    db.batch_execute(END_WAITS_UP).await.unwrap();
    db.batch_execute(WORK_CAUSE_UP).await.unwrap();
    assert_eq!(intake_end(&mut db, a, event).await, "blocked/head_changed");
    assert_eq!(
        status_of(&f, &room, &f.outsider.p, event).await,
        ended(false)
    );
}
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn budget_execution_v3_schema19_atomic_upgrade_reopen_preserves_original_receipts() {
    let (f, r, _, m, i) = Box::pin(fixture()).await;
    let before = json!(
        f.domain
            .agent_budget(&f.outsider.p, &f.policy, &r.id)
            .await
            .unwrap()
    );
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(include_str!("management_shared_claude_down.sql"))
        .await
        .unwrap();
    db.batch_execute(include_str!("management_shared_context_v2_down.sql"))
        .await
        .unwrap();
    db.batch_execute(include_str!("management_pool_agents_remove_test.sql"))
        .await
        .unwrap();
    db.batch_execute(include_str!("management_project_manager_remove_test.sql"))
        .await
        .unwrap();
    db.batch_execute(include_str!("management_shared_budget_remove_test.sql"))
        .await
        .unwrap();
    db.batch_execute("CREATE TABLE hagency_agent_v1.management_shared_work_refusals(dummy text)")
        .await
        .unwrap();
    assert!(
        DomainStore::open(&f.url, "example.test", "_hagency_test_")
            .await
            .is_err()
    );
    assert_eq!(
        sql_query("SELECT version::bigint AS count FROM hagency_agent_v1.management_deployment")
            .get_result::<Count>(&mut db)
            .await
            .unwrap()
            .count,
        19
    );
    db.batch_execute("DROP TABLE hagency_agent_v1.management_shared_work_refusals")
        .await
        .unwrap();
    let domain = DomainStore::open(&f.url, "example.test", "_hagency_test_")
        .await
        .unwrap();
    assert_eq!(
        before,
        json!(
            domain
                .agent_budget(&f.outsider.p, &f.policy, &r.id)
                .await
                .unwrap()
        )
    );
    let d = domain
        .start_shared_budget_attempt(&f.owner.p, &f.policy, i.clone(), &m.gateway)
        .await
        .unwrap();
    let reopened = DomainStore::open(&f.url, "example.test", "_hagency_test_")
        .await
        .unwrap();
    assert_eq!(
        d.command_digest,
        reopened
            .start_shared_budget_attempt(&f.owner.p, &f.policy, i, &m.gateway)
            .await
            .unwrap()
            .command_digest
    );
    assert!(
        db.batch_execute("DELETE FROM hagency_agent_v1.management_shared_budget_attempts")
            .await
            .is_err()
    );
}

#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn budget_execution_v3_unstarted_receipt_advances_head_without_process_or_work() {
    let (f, _r, _admin, m, mut i) = Box::pin(fixture()).await;
    let d = f
        .domain
        .start_shared_budget_attempt(&f.owner.p, &f.policy, i.clone(), &m.gateway)
        .await
        .unwrap();
    let mut receipt = evidence(&d, "not_started", 240);
    receipt.receipt.process_digest = None;
    assert!(
        f.domain
            .record_shared_budget_attempt_process(
                &f.owner.p,
                &f.policy,
                &d.command.command_id,
                receipt.clone()
            )
            .await
            .is_err(),
        "must first be permanently fenced"
    );
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("UPDATE hagency_agent_v1.management_shared_runtimes SET permanent_fence=true,activity_until_ms=0 WHERE id=$1").bind::<Text,_>(&d.command.command_id).execute(&mut db).await.unwrap();
    let cleanup = f
        .domain
        .poll_shared_budget_attempt(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .unwrap();
    assert!(cleanup.cleanup_allowed);
    assert!(!cleanup.execution_allowed);
    receipt.token = cleanup.token;
    let ack = f
        .domain
        .record_shared_budget_attempt_process(
            &f.owner.p,
            &f.policy,
            &d.command.command_id,
            receipt.clone(),
        )
        .await
        .unwrap();
    assert_eq!(ack.state, "stopped");
    assert!(ack.activity.is_none());
    assert_eq!(
        f.domain
            .record_shared_budget_attempt_process(
                &f.owner.p,
                &f.policy,
                &d.command.command_id,
                receipt.clone()
            )
            .await
            .unwrap()
            .receipt_digest,
        ack.receipt_digest
    );
    let mut fabricated = evidence(&d, "qualified", 241);
    fabricated.token = receipt.token.clone();
    assert!(
        f.domain
            .record_shared_budget_attempt_process(
                &f.owner.p,
                &f.policy,
                &d.command.command_id,
                fabricated
            )
            .await
            .is_err()
    );
    i.start_intent_id = "after_unstarted".into();
    i.predecessor.command_id = d.command.command_id.clone();
    i.predecessor.command_digest = d.command_digest.clone();
    i.predecessor.process_attempt = d.command.process_attempt;
    i.predecessor.process_digest = String::new();
    i.predecessor.stopped_receipt_digest = ack.receipt_digest;
    i.budget_observation.observed_ledger_revision = 241;
    let next = f
        .domain
        .start_shared_budget_attempt(&f.owner.p, &f.policy, i, &m.gateway)
        .await
        .unwrap();
    assert_eq!(next.command.process_attempt, d.command.process_attempt + 1);
    assert!(next.execution_allowed);
    let q = f
        .domain
        .record_shared_budget_attempt_process(
            &f.owner.p,
            &f.policy,
            &next.command.command_id,
            evidence(&next, "qualified", 250),
        )
        .await
        .unwrap();
    assert!(q.activity.is_some());
    sql_query("UPDATE hagency_agent_v1.management_shared_runtimes SET permanent_fence=true,activity_until_ms=0 WHERE id=$1").bind::<Text,_>(&next.command.command_id).execute(&mut db).await.unwrap();
    let mut invalid = evidence(&next, "not_started", 251);
    invalid.receipt.process_digest = None;
    assert!(
        f.domain
            .record_shared_budget_attempt_process(
                &f.owner.p,
                &f.policy,
                &next.command.command_id,
                invalid
            )
            .await
            .is_err(),
        "a process that acquired activity cannot become never-started"
    );
    let historical = f
        .domain
        .recover_shared_budget_attempt(
            &f.owner.p,
            &f.policy,
            &d.command.command_id,
            crate::management_agent_runtime_types::ManagedRuntimeRecoverInput {
                command_digest: d.command_digest,
                observation_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(historical.recorded.unwrap().state, "not_started");
    assert!(!historical.execution_allowed);
    assert!(!historical.cleanup_allowed);
}

#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn budget_execution_v3_long_reply_http_recovery_and_matrix_delivery() {
    for (index,body) in ["研".repeat(6000)+"Offline answer.","x".repeat(32*1024),"\n".repeat(20*1024),"## 调研结果\n\n**结论**\n\n| GPU | 显存 |\n|---|---|\n| RTX | 96GB |\n\n[来源](https://example.org)\n\n".to_owned()+&"正文\n\n".repeat(2000)].into_iter().enumerate() {
        let(f,r,_admin,m,i)=Box::pin(fixture()).await;
        let(d,a)=started(&f,&m,i).await;
        let w=queued(&f,&r,&m,&a,&format!("long_answer_{index}")).await;
        f.domain.acknowledge_shared_budget_work(&f.owner.p,&f.policy,input(&a,&w),&m.gateway).await.unwrap();
        f.domain.start_current_budget_work(&f.owner.p,&f.policy,input(&a,&w),&m.gateway).await.unwrap();
        let mut upload=usage(&f,&d,&w,260,37,"completed").await;
        upload.receipt.body=Some(body.clone());upload.receipt.body_digest=Some(crate::hash(&body));
        let svc=service(&f,true);
        let ack=post(&svc,&format!("shared-execution/work/{}/result",w.id),&f.owner.token,json!(upload),StatusCode::OK).await;
        assert_eq!(ack["replyState"],"pending");
        let recovered=post(&svc,&format!("shared-execution/work/{}/recover",w.id),&f.owner.token,json!({"runtimeCommandDigest":d.command_digest,"workDigest":allocation_digest(&w).unwrap()}),StatusCode::OK).await;
        assert_eq!(recovered["ticket"]["recorded"]["body"],body);
        let sender=work::sender().await;
        f.domain.send_shared_replies(&f.policy,&m.gateway,&sender.matrix,&mut String::new()).await.unwrap();
        let calls=sender.calls.lock().unwrap();
        assert_eq!(calls.len(),1);
        assert_eq!(calls[0].1["body"],body);
        if index==3 {
            assert_eq!(calls[0].1["format"],"org.matrix.custom.html");
            let rich=calls[0].1["formatted_body"].as_str().unwrap();
            assert!(rich.contains("<h2>") && rich.contains("<table>") && rich.contains("<strong>"));
            assert_eq!(calls[0].1["m.relates_to"]["event_id"],w.thread_root);
        }
    }
}

/// An encrypted message that its owner's daemon reads only once its 24
/// hours are over is admitted ended (`expired`), and the Agent's running
/// process is never given it as work, though the daemon was given it to
/// read; one read within its day is.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn an_encrypted_message_read_past_its_day_never_becomes_work() {
    use crate::identity::CLAIM_WINDOW_MS;
    let (mut f, r, _, m, i) = Box::pin(fixture()).await;
    f.policy = f
        .policy
        .with_shared_durable_intake(true)
        .with_shared_demands(true)
        .with_shared_thread_context(true);
    let control = f
        .domain
        .change_shared_run_control(
            &f.outsider.p,
            &f.policy,
            &i.assignment_id,
            intake_tests::change("encrypted_late_arm", 1, "running"),
            &m.gateway,
        )
        .await
        .unwrap()
        .control;
    let room = read_matrix(&f, &r).await.room_id;
    m.states.lock().unwrap().get_mut(&room).unwrap().push(json!({"type":"m.room.encryption","state_key":"","content":{"algorithm":"m.megolm.v1.aes-sha2"}}));
    let assignment = i.assignment_id.clone();
    let (_d, a) = started(&f, &m, i).await;
    // Ingress stamps a message by this host's clock, the run by the
    // database's.
    while control
        .running_since_ms
        .is_some_and(|since| crate::api::now_ms() <= since)
    {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    let sealed = async |id: &str| {
        let mut e = work::message(&f, &r, id).await;
        e.encrypted = true;
        e.body.clear();
        e.mentioned_mxids.clear();
        f.domain
            .route_shared_event(&f.policy, &e, crate::api::now_ms(), &m.gateway)
            .await
            .unwrap();
        e.event_id
    };
    let confirm = async |event: &str| {
        f.domain.shared_crypto_confirm(&f.owner.p,serde_json::from_value(json!({"assignmentId":assignment,"eventId":event,"addressed":true,"mentioned":true})).unwrap(),&m.gateway).await.unwrap()
    };
    let late = sealed("read_late").await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("UPDATE hagency_agent_v1.management_shared_e2ee_candidates SET received_at_ms=received_at_ms-$2 WHERE event_id=$1")
        .bind::<Text, _>(&late)
        .bind::<BigInt, _>(86_400_000 + CLAIM_WINDOW_MS + 1_000)
        .execute(&mut db)
        .await
        .unwrap();
    let poll = f.domain.shared_crypto_poll(&f.owner.p, None).await.unwrap();
    assert!(poll.to_string().contains(&late), "{poll}");
    assert_eq!(confirm(&late).await, json!({"confirmed": true}));
    let work = async || {
        f.domain
            .poll_shared_budget_work(&f.owner.p, &f.policy, a.authority.clone(), &m.gateway)
            .await
            .unwrap()
            .map(|w| w.event_id)
    };
    assert_eq!(work().await, None);
    assert!(
        f.domain
            .poll_shared_budget_demand(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .demand
            .is_none()
    );
    let items = f
        .domain
        .shared_intake_history(
            &f.outsider.p,
            &assignment,
            crate::management_shared_intake_types::SharedIntakeQuery { after: None },
        )
        .await
        .unwrap()
        .items;
    assert_eq!(
        items
            .iter()
            .map(|i| json!([i.event_id, i.state, i.reason]))
            .collect::<Vec<_>>(),
        [json!([late, "expired", "event_expired"])]
    );
    let fresh = sealed("read_fresh").await;
    assert_eq!(confirm(&fresh).await, json!({"confirmed": true}));
    assert_eq!(work().await, Some(fresh));
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn encrypted_shared_budget_work_keeps_plaintext_out_of_results_and_sends() {
    let (mut f, r, _, m, mut i) = Box::pin(fixture()).await;
    i.tool_policy = Some(
        crate::management_shared_tool_policy::SharedAgentToolPolicy {
            mode: "standard".into(),
            revision: 1,
        },
    );
    f.policy = f
        .policy
        .with_shared_durable_intake(true)
        .with_shared_demands(true)
        .with_shared_thread_context(true);
    f.domain
        .change_shared_run_control(
            &f.outsider.p,
            &f.policy,
            &i.assignment_id,
            intake_tests::change("encrypted_arm", 1, "running"),
            &m.gateway,
        )
        .await
        .unwrap();
    let room = read_matrix(&f, &r).await.room_id;
    m.states.lock().unwrap().get_mut(&room).unwrap().push(json!({"type":"m.room.encryption","state_key":"","content":{"algorithm":"m.megolm.v1.aes-sha2"}}));
    let (d, a) = started(&f, &m, i).await;
    let mut e = work::message(&f, &r, "encrypted_budget").await;
    e.encrypted = true;
    e.body.clear();
    e.mentioned_mxids.clear();
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    // Ingress uses the application clock. PostgreSQL's bigint cast rounds and
    // can put this event one millisecond in the future relative to that clock.
    let now = crate::api::now_ms();
    f.domain
        .route_shared_event(&f.policy, &e, now, &m.gateway)
        .await
        .unwrap();
    f.domain.shared_crypto_confirm(&f.owner.p,serde_json::from_value(json!({"assignmentId":d.command.assignment_id,"eventId":e.event_id,"addressed":true,"mentioned":true})).unwrap(),&m.gateway).await.unwrap();
    let w = f
        .domain
        .poll_shared_budget_work(&f.owner.p, &f.policy, a.authority.clone(), &m.gateway)
        .await
        .unwrap()
        .unwrap();
    assert!(w.encrypted);
    assert_eq!(w.body, w.event_id);
    let mode = f
        .domain
        .shared_budget_work_input_mode(
            &f.owner.p,
            &w.id,
            crate::management_shared_context_types::SharedWorkEvidenceInput {
                runtime_command_digest: d.command_digest.clone(),
                work_digest: allocation_digest(&w).unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(mode.mode, "plain_text_v1");
    f.domain
        .acknowledge_shared_budget_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
        .await
        .unwrap();
    f.domain
        .start_current_budget_work(&f.owner.p, &f.policy, input(&a, &w), &m.gateway)
        .await
        .unwrap();
    f.domain
        .authorize_shared_room_send(&f.owner.p, &f.policy, &w.id, &m.gateway)
        .await
        .unwrap();
    let puppet = read_matrix(&f, &r).await.puppet_mxid;
    sql_query("INSERT INTO hagency_agent_v1.executor_matrix_devices(scope_id,puppet_mxid,device_id,executor_device_id,executor_generation,kind) VALUES($1,$2,'HAGE2EEAPPROVAL',$3,$4,'shared')").bind::<Text,_>(&d.command.assignment_id).bind::<Text,_>(&puppet).bind::<Text,_>(f.owner.p.device_id.as_deref().unwrap()).bind::<BigInt,_>(f.owner.p.device_generation.unwrap()).execute(&mut db).await.unwrap();
    let register = json!({"authority":a.authority,"workId":w.id,"workDigest":allocation_digest(&w).unwrap(),"id":format!("sap_encrypted_{}",w.id),"remainingMs":100000,"request":{"encrypted":{"algorithm":"m.olm.v1.curve25519-aes-sha2","requestDigest":"a".repeat(64),"deviceId":"HAGE2EEAPPROVAL"},"sessionAllowed":true,"managerCanDecide":false}});
    let mut leaking = register.clone();
    leaking["request"]["params"] = json!({"command":"private command"});
    assert!(
        f.domain
            .register_shared_approval(&f.owner.p, serde_json::from_value(leaking).unwrap())
            .await
            .is_err()
    );
    let mut wrong = register.clone();
    wrong["request"]["encrypted"]["deviceId"] = json!("HAGE2EEOTHER");
    assert!(
        f.domain
            .register_shared_approval(&f.owner.p, serde_json::from_value(wrong).unwrap())
            .await
            .is_err()
    );
    let created = f
        .domain
        .register_shared_approval(
            &f.owner.p,
            serde_json::from_value(register.clone()).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(created["approval"]["agentMxid"], puppet);
    assert_eq!(created["approval"]["managerMxid"], f.outsider.p.mxid);
    assert_eq!(
        f.domain
            .shared_approval(&f.owner.p, &format!("sap_encrypted_{}", w.id))
            .await
            .unwrap()["digest"],
        created["digest"]
    );
    assert_eq!(
        f.domain
            .shared_approval(&f.outsider.p, &format!("sap_encrypted_{}", w.id))
            .await
            .unwrap()["canDecide"],
        false
    );
    assert_eq!(
        f.domain
            .register_shared_approval(
                &f.owner.p,
                serde_json::from_value(register.clone()).unwrap()
            )
            .await
            .unwrap(),
        created
    );
    let mut changed = register;
    changed["request"]["encrypted"]["requestDigest"] = json!("b".repeat(64));
    assert!(
        f.domain
            .register_shared_approval(&f.owner.p, serde_json::from_value(changed).unwrap())
            .await
            .is_err()
    );
    let decide = json!({"id":format!("sap_encrypted_{}",w.id),"digest":created["digest"],"decision":"approve_session"});
    assert!(
        f.domain
            .decide_shared_approval(
                &f.outsider.p,
                serde_json::from_value(decide.clone()).unwrap()
            )
            .await
            .is_err()
    );
    f.domain
        .decide_shared_approval(&f.owner.p, serde_json::from_value(decide).unwrap())
        .await
        .unwrap();
    let take = json!({"authority":a.authority,"id":format!("sap_encrypted_{}",w.id),"digest":created["digest"]});
    let consumed = f
        .domain
        .take_shared_approval(&f.owner.p, serde_json::from_value(take.clone()).unwrap())
        .await
        .unwrap();
    assert_eq!(consumed["decidedByMxid"], f.owner.p.mxid);
    assert_eq!(consumed["decision"], "approve_session");
    assert!(
        f.domain
            .take_shared_approval(&f.owner.p, serde_json::from_value(take).unwrap())
            .await
            .is_err()
    );
    // A request the sender decides: the owner neither sees nor decides it.
    let id = format!("sap_sender_{}", w.id);
    let mut sender = json!({"authority":a.authority,"workId":w.id,"workDigest":allocation_digest(&w).unwrap(),"id":id,"remainingMs":100000,"requesterDecides":true,"request":{"encrypted":{"algorithm":"m.olm.v1.curve25519-aes-sha2","requestDigest":"c".repeat(64),"deviceId":"HAGE2EEAPPROVAL"},"sessionAllowed":false,"managerCanDecide":false}});
    assert!(
        f.domain
            .register_shared_approval(&f.owner.p, serde_json::from_value(sender.clone()).unwrap())
            .await
            .is_err()
    );
    sender["request"]["managerCanDecide"] = json!(true);
    let created = f
        .domain
        .register_shared_approval(&f.owner.p, serde_json::from_value(sender.clone()).unwrap())
        .await
        .unwrap();
    assert_eq!(created["approval"]["deciderMxid"], w.requester_mxid);
    assert_eq!(w.requester_mxid, f.outsider.p.mxid);
    let mut old_style = sender.clone();
    old_style["requesterDecides"] = json!(false);
    assert!(
        f.domain
            .register_shared_approval(&f.owner.p, serde_json::from_value(old_style).unwrap())
            .await
            .is_err()
    );
    assert!(f.domain.shared_approval(&f.owner.p, &id).await.is_err());
    let listed = |value: &Value| {
        value["approvals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["approval"]["id"] == id.as_str())
    };
    let query = || serde_json::from_value(json!({"roomId":w.room_id})).unwrap();
    assert!(!listed(
        &f.domain
            .shared_approvals(&f.owner.p, query())
            .await
            .unwrap()
    ));
    let outsider = f
        .domain
        .shared_approvals(&f.outsider.p, query())
        .await
        .unwrap();
    assert!(listed(&outsider));
    assert_eq!(
        f.domain.shared_approval(&f.outsider.p, &id).await.unwrap()["canDecide"],
        true
    );
    let decide = json!({"id":id,"digest":created["digest"],"decision":"approve_once"});
    assert!(
        f.domain
            .decide_shared_approval(&f.owner.p, serde_json::from_value(decide.clone()).unwrap())
            .await
            .is_err()
    );
    f.domain
        .decide_shared_approval(&f.outsider.p, serde_json::from_value(decide).unwrap())
        .await
        .unwrap();
    let take = json!({"authority":a.authority,"id":id,"digest":created["digest"]});
    let consumed = f
        .domain
        .take_shared_approval(&f.owner.p, serde_json::from_value(take).unwrap())
        .await
        .unwrap();
    assert_eq!(consumed["decidedByMxid"], f.outsider.p.mxid);
    assert_eq!(consumed["decision"], "approve_once");
    assert_eq!(consumed["ownerApproved"], false);
    let mut result = usage(&f, &d, &w, 260, 12, "completed").await;
    assert!(
        f.domain
            .record_shared_work_result(&f.owner.p, &f.policy, &w.id, result.clone())
            .await
            .is_err()
    );
    let body=json!({"algorithm":"m.megolm.v1.aes-sha2","delivery":"sent","roomId":w.room_id,"eventId":"$encrypted_answer"}).to_string();
    result.receipt.body_digest = Some(crate::hash(&body));
    result.receipt.body = Some(body);
    let ack = f
        .domain
        .record_shared_work_result(&f.owner.p, &f.policy, &w.id, result.clone())
        .await
        .unwrap();
    assert_eq!(ack.reply_state.as_deref(), Some("sent"));
    let again = f
        .domain
        .record_shared_work_result(&f.owner.p, &f.policy, &w.id, result)
        .await
        .unwrap();
    assert_eq!(again.receipt_digest, ack.receipt_digest);
    let calls = m.calls.lock().unwrap().len();
    f.domain
        .send_shared_replies(&f.policy, &m.gateway, &m.matrix, &mut String::new())
        .await
        .unwrap();
    assert_eq!(
        m.calls.lock().unwrap().len(),
        calls,
        "server must never publish encrypted answers as plaintext"
    );
}

async fn wait_for_db_time(f: &Fixture, at: i64) {
    loop {
        let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
        let now = sql_query("SELECT (extract(epoch from clock_timestamp())*1000)::bigint AS now")
            .get_result::<Clock>(&mut db)
            .await
            .unwrap()
            .now;
        if now > at {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis((at - now + 20) as u64)).await;
    }
}
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn budget_execution_v3_uncertain_claim_is_time_bounded_and_chain_continues() {
    let (f, _r, _admin, m, mut i) = Box::pin(fixture()).await;
    let (d, a) = started(&f, &m, i.clone()).await;
    // Claimed and qualified, then silent. Lapsed leases are awaited for real.
    wait_for_db_time(&f, d.command.expires_at_ms.max(a.expires_at_ms)).await;
    let deadline = d.command.expires_at_ms + 30_000 + 180_000;
    let mut timeout = evidence(&d, "stopped", 245);
    timeout.receipt.reason = Some("uncertain_timeout".into());
    f.domain
        .set_management_test_clock(deadline - 1000)
        .await
        .unwrap();
    let fenced = f
        .domain
        .poll_shared_budget_attempt(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fenced.command.command_id, d.command.command_id);
    assert!(fenced.cleanup_allowed && !fenced.execution_allowed);
    timeout.token = fenced.token.clone();
    assert!(
        f.domain
            .record_shared_budget_attempt_process(
                &f.owner.p,
                &f.policy,
                &d.command.command_id,
                timeout.clone()
            )
            .await
            .is_err(),
        "within the grace period"
    );
    f.domain
        .set_management_test_clock(deadline + 1000)
        .await
        .unwrap();
    let swept = f
        .domain
        .poll_shared_budget_attempt(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(swept.command.command_id, d.command.command_id);
    assert!(swept.cleanup_allowed && !swept.execution_allowed);
    timeout.token = swept.token.clone();
    let ack = f
        .domain
        .record_shared_budget_attempt_process(&f.owner.p, &f.policy, &d.command.command_id, timeout)
        .await
        .unwrap();
    assert_eq!(ack.state, "stopped");
    i.start_intent_id = "after_uncertain_v3".into();
    i.predecessor.command_id = d.command.command_id.clone();
    i.predecessor.command_digest = d.command_digest.clone();
    i.predecessor.process_attempt = d.command.process_attempt;
    i.predecessor.stopped_receipt_digest = ack.receipt_digest;
    i.predecessor.process_digest = "d".repeat(64);
    i.budget_observation.observed_ledger_revision = 246;
    let next = f
        .domain
        .start_shared_budget_attempt(&f.owner.p, &f.policy, i, &m.gateway)
        .await
        .unwrap();
    assert!(next.execution_allowed);
    assert_eq!(next.command.process_attempt, d.command.process_attempt + 1);
    f.domain.reset_management_test_clock().await.unwrap();
}
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn budget_execution_v3_process_revision_is_free_again_in_a_newly_declared_ledger() {
    let (f, r, admin, m, i) = Box::pin(fixture()).await;
    let assignment = i.assignment_id.clone();
    replace_ledger(&f).await;
    started(&f, &m, i).await;
    revoke(&f, &r, &admin).await;
    // The budget successor's evidence 240 is the new ledger's and taken. The
    // applied increase was mutation 230 of the ledger that was replaced.
    let fence = poll(&f).await;
    assert_eq!(
        submit(&f, &fence, fence_at(&fence, 240))
            .await
            .unwrap_err()
            .to_string(),
        "agent_executor_ledger_revision_changed"
    );
    submit(&f, &fence, fence_at(&fence, 230)).await.unwrap();
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    assert!(sql_query("SELECT array_agg(o.ledger_epoch ORDER BY o.ledger_revision)=ARRAY[0,0,1]::bigint[] AS matched FROM hagency_agent_v1.management_shared_process_receipts o JOIN hagency_agent_v1.management_shared_runtimes r ON r.id=o.runtime_id WHERE r.assignment_id=$1").bind::<Text, _>(&assignment).get_result::<Check>(&mut db).await.unwrap().matched);
}
/// A message that waited out its time (its 24 hours, cut here to a minute)
/// reads as ended one claim window later, before any poll records it, and
/// reading it writes nothing. The end the budget poll records, and a message
/// that arrived already past its 24 hours, read the same.
#[tokio::test]
#[ignore = "dedicated PostgreSQL"]
async fn budget_execution_v3_message_past_its_time_reads_ended_before_any_poll() {
    #[derive(QueryableByName)]
    struct Saved {
        #[diesel(sql_type=Text)]
        payload: String,
    }
    let (mut f, r, _, m, i) = Box::pin(fixture()).await;
    running(&mut f, &m, &i.assignment_id).await;
    let received = retain_event(&f, &r, &m, "budget_waits_out").await;
    // Its time ends a minute after it arrived, not a day: a day ahead can be
    // past the month the fixture's grant runs for, where its Agent no longer
    // serves and nothing can be sent again.
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(&format!(
        "ALTER TABLE hagency_agent_v1.management_shared_intake DISABLE TRIGGER USER;\
         UPDATE hagency_agent_v1.management_shared_intake SET expires_at_ms=received_at_ms+60000 WHERE assignment_id='{id}' AND event_id='$budget_waits_out';\
         ALTER TABLE hagency_agent_v1.management_shared_intake ENABLE TRIGGER USER",
        id = i.assignment_id
    ))
    .await
    .unwrap();
    let offer = offered(&f).await;
    assert_eq!(offer.offer.event_id, "$budget_waits_out");
    let room = work::message(&f, &r, "scope").await.room_id;
    let readers = [(&f.outsider.p, true), (&f.owner.p, false)];
    for (reader, _) in readers {
        assert_eq!(
            status_of(&f, &room, reader, "$budget_waits_out").await,
            json!(["pending", null, null, false])
        );
    }
    // A claim window after its time, with no poll in between.
    f.domain
        .set_management_test_clock(received + 60_000 + crate::identity::CLAIM_WINDOW_MS)
        .await
        .unwrap();
    for (reader, again) in readers {
        assert_eq!(
            status_of(&f, &room, reader, "$budget_waits_out").await,
            json!(["expired", "event_expired", "event_expired", again])
        );
    }
    let state = sql_query(
        "SELECT state AS payload FROM hagency_agent_v1.management_shared_intake WHERE event_id=$1",
    )
    .bind::<Text, _>("$budget_waits_out")
    .get_result::<Saved>(&mut db)
    .await
    .unwrap()
    .payload;
    assert_eq!(state, "pending", "a read records nothing");
    // The budget poll records this end as the demand's terminal `expired`,
    // which reads as the same end. The row is written here as that poll
    // writes it.
    let payload =
        serde_json::to_string(&json!({"demandDigest":offer.demand_digest,"reason":"expired"}))
            .unwrap();
    sql_query("INSERT INTO hagency_agent_v1.management_shared_budget_demand_terminals VALUES($1,'expired',$2,$3)")
        .bind::<Text, _>(&offer.offer.demand_id)
        .bind::<Text, _>(&payload)
        .bind::<Text, _>(crate::hash(&payload))
        .execute(&mut db)
        .await
        .unwrap();
    for (reader, again) in readers {
        assert_eq!(
            status_of(&f, &room, reader, "$budget_waits_out").await,
            json!(["expired", "event_expired", "event_expired", again])
        );
    }
    f.domain.reset_management_test_clock().await.unwrap();
    // Received already past its 24 hours: recorded expired when it arrives.
    let now = sql_query("SELECT (extract(epoch from clock_timestamp())*1000)::bigint AS now")
        .get_result::<Clock>(&mut db)
        .await
        .unwrap()
        .now;
    f.domain
        .route_shared_event(
            &f.policy,
            &work::message(&f, &r, "budget_arrived_late").await,
            now - 86_400_000 - 1_000,
            &m.gateway,
        )
        .await
        .unwrap();
    for (reader, again) in readers {
        assert_eq!(
            status_of(&f, &room, reader, "$budget_arrived_late").await,
            json!(["expired", "event_expired", "event_expired", again])
        );
    }
}
