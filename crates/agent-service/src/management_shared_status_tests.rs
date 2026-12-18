//! What a message's status says once it ended without a turn, read from every
//! record that can end it; whether its Agent serves, by the check that the
//! polls make; the polls past what they cannot offer; and the time bound past
//! an attempt it cannot stop.
use super::*;

/// How v2 left a message before a budget was applied to its Agent.
#[derive(Clone, Copy, Debug)]
enum V2End {
    /// Its start reported a process, which the time bound then gave up: it
    /// ended (`time_bound_stopped`).
    Interrupted,
    /// Its start never reported one: the time bound stopped it, and the
    /// computer asked for no retry. It still waits for the computer's
    /// evidence, and the budget ends it (`budget_applied`).
    NeverReported,
    /// Its usage could not be represented.
    Unrepresentable,
}

/// A budget applied after v2 started or ended the oldest message retires v2
/// for that Agent: the message can be neither bound there nor started under
/// the budget. It ends (one that v2 ended keeps that end), its sender may
/// send it again where a copy could run, and the budget queue offers the
/// next message instead of waiting behind it.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn budget_queue_moves_past_a_message_v2_ended_before_the_budget() {
    for end in [
        V2End::Interrupted,
        V2End::NeverReported,
        V2End::Unrepresentable,
    ] {
        let (mut f, r, admin, _a, m) = Box::pin(setup()).await;
        f.policy = f
            .policy
            .clone()
            .with_agent_budget_deltas(true)
            .with_shared_budget_execution(true);
        let (d, _) = qualify(&f).await;
        let stopped = attempts::stop(&f, &d, 201).await;
        // Event IDs are unique across the cases: they share one database.
        let (ended, next) = (format!("v2_ended_{end:?}"), format!("v2_next_{end:?}"));
        retain(&f, &r, &m, &ended).await;
        retain(&f, &r, &m, &next).await;
        let (ended, next) = (format!("${ended}"), format!("${next}"));
        let lost = demand(&f).await;
        assert_eq!(lost.offer.event_id, ended);
        if let V2End::Unrepresentable = end {
            f.domain
                .block_shared_demand(
                    &f.owner.p,
                    &lost.offer.demand_id,
                    SharedDemandBlockInput {
                        demand_digest: lost.demand_digest.clone(),
                        expected_control_revision: lost.offer.control_revision,
                        reason: "usage_unrepresentable".into(),
                        budget: None,
                        retries: false,
                        reoffers: false,
                    },
                )
                .await
                .unwrap();
        } else {
            let issued = start_lapsed(&f, &m, &lost, start_input(&lost, &d, &stopped)).await;
            if let V2End::Interrupted = end {
                f.domain
                    .set_management_test_clock(issued.command.issued_at_ms + 1_000)
                    .await
                    .unwrap();
                record(&f, &issued, attempts::result(&issued, "qualified", 210))
                    .await
                    .unwrap();
            }
            f.domain
                .set_management_test_clock(issued.command.expires_at_ms + 30_000 + 180_000 + 1_000)
                .await
                .unwrap();
            for _ in 0..64 {
                if runtime_state(&f, &issued.command.command_id).await.0 == "stopped" {
                    break;
                }
                f.domain.sweep_shared_attempt_timeouts().await.unwrap();
            }
            f.domain.reset_management_test_clock().await.unwrap();
            assert_eq!(
                runtime_state(&f, &issued.command.command_id).await.0,
                "stopped",
                "{end:?}"
            );
        }
        let room = work::message(&f, &r, "scope").await.room_id;
        // How the message reads once it ended, and whether its sender may
        // send it again. A block on usage without a budget ends it at once,
        // reads as cancelled and keeps its cause as the end; a copy would be
        // blocked the same way, since this Agent has no periods to turn.
        // Reading writes nothing.
        let (read_end, again) = match end {
            V2End::Unrepresentable => (json!(["cancelled", null, "usage_unrepresentable"]), false),
            V2End::Interrupted => (
                json!(["blocked", "head_changed", "time_bound_stopped"]),
                true,
            ),
            V2End::NeverReported => (json!(["blocked", "head_changed", "budget_applied"]), true),
        };
        let reads = |again: bool| {
            let mut read = read_end.clone();
            read.as_array_mut().unwrap().push(json!(again));
            read
        };
        if let V2End::Unrepresentable = end {
            assert_eq!(
                status_of(&f, &room, &f.outsider.p, &ended).await,
                reads(false)
            );
            // Its time running out changes nothing.
            f.domain
                .set_management_test_clock(db_now(&f).await + 86_400_000 + 1_000)
                .await
                .unwrap();
            let late = status_of(&f, &room, &f.outsider.p, &ended).await;
            f.domain.reset_management_test_clock().await.unwrap();
            assert_eq!(late, reads(false));
        }
        budget_tests::apply_delta(&f, &r, &admin, 25, 230).await;
        // Read before any budget poll, the message the budget retired reads
        // as ended already, as the poll then records it; one v2 had ended
        // keeps its end.
        assert_eq!(
            status_of(&f, &room, &f.outsider.p, &ended).await,
            reads(again),
            "{end:?}"
        );
        let offered = f
            .domain
            .poll_shared_budget_demand(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .demand
            .unwrap_or_else(|| panic!("{end:?}: the next message is offered"));
        assert_eq!(offered.offer.event_id, next, "{end:?}");
        for (reader, again) in [(&f.outsider.p, again), (&f.owner.p, false)] {
            assert_eq!(
                status_of(&f, &room, reader, &ended).await,
                reads(again),
                "{end:?}"
            );
        }
        assert_eq!(
            status_of(&f, &room, &f.outsider.p, &next).await,
            json!(["pending", null, null, false]),
            "{end:?}"
        );
    }
}

/// The status lists the reader's 16 newest messages in the room, newest
/// first: their own, and every message to an Agent they own.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn chat_status_lists_the_readers_sixteen_newest_messages() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    for n in 0..17 {
        retain(&f, &r, &m, &format!("cut_{n:02}")).await;
    }
    let room = work::message(&f, &r, "scope").await.room_id;
    let newest: Vec<String> = (1..17).rev().map(|n| format!("$cut_{n:02}")).collect();
    for reader in [&f.outsider.p, &f.owner.p] {
        let query = serde_json::from_value(json!({"roomId": room})).unwrap();
        let read = f.domain.shared_approvals(reader, query).await.unwrap();
        let shown: Vec<String> = read["executions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["eventId"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(shown, newest);
    }
}

/// Moves the end of the allocation that `r`'s Agent is reserved under to
/// `at`, and returns the end it had.
pub(super) async fn allocation_ends(f: &Fixture, r: &ManagedAgentRequest, at: i64) -> i64 {
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    let before = sql_query("SELECT al.expires_at_ms AS count FROM hagency_agent_v1.management_allocations al JOIN hagency_agent_v1.management_agent_requests r ON r.allocation_id=al.id WHERE r.id=$1")
        .bind::<Text, _>(&r.id)
        .get_result::<Count>(&mut db)
        .await
        .unwrap()
        .count;
    sql_query("UPDATE hagency_agent_v1.management_allocations SET expires_at_ms=$2 WHERE id=(SELECT allocation_id FROM hagency_agent_v1.management_agent_requests WHERE id=$1)")
        .bind::<Text, _>(&r.id)
        .bind::<BigInt, _>(at)
        .execute(&mut db)
        .await
        .unwrap();
    before
}

/// Points the intake of `event` at a room binding of its Agent that was left,
/// as leaving or pausing an additional room leaves a message received there.
/// This fixture's Agent has no additional room, so the binding is written
/// here, with the rules that guard both rows off for these two writes.
async fn binding_left(f: &Fixture, a: &PendingManagedAssignment, event: &str) {
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(&format!(
        "ALTER TABLE hagency_agent_v1.shared_agent_rooms DISABLE TRIGGER USER;\
         INSERT INTO hagency_agent_v1.shared_agent_rooms(id,assignment_id,agent_id,project_id,room_id,state) SELECT 'srb_left_'||a.id,a.id,a.agent_id,r.domain_project_id,r.room_id,'left' FROM hagency_agent_v1.management_shared_assignments a JOIN hagency_agent_v1.management_agent_requests r ON r.id=a.request_id WHERE a.id='{id}';\
         ALTER TABLE hagency_agent_v1.shared_agent_rooms ENABLE TRIGGER USER;\
         ALTER TABLE hagency_agent_v1.management_shared_intake DISABLE TRIGGER USER;\
         UPDATE hagency_agent_v1.management_shared_intake SET room_binding_id='srb_left_'||assignment_id,room_binding_generation=1 WHERE assignment_id='{id}' AND event_id='{event}';\
         ALTER TABLE hagency_agent_v1.management_shared_intake ENABLE TRIGGER USER",
        id = a.id
    ))
    .await
    .unwrap();
}

/// An Agent whose reservation's time is over serves no new message, by the
/// one check that a new message meets when it arrives and that the polls
/// make: its sender is not offered to send a message again, a new message is
/// blocked when it arrives, and the poll offers none of its messages. Each
/// reads the time now: with the end moved back, the Agent serves again (no
/// read of its room membership comes between, as that read withdraws a
/// reservation whose time is over for good). A replaced ledger withdraws it.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn an_agent_whose_reservation_time_is_over_is_offered_nothing() {
    let (f, r, _admin, a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    attempts::stop(&f, &d, 201).await;
    let room = work::message(&f, &r, "scope").await.room_id;
    // A message stopped while it waited has ended, and its sender may send
    // it again while the Agent serves.
    retain(&f, &r, &m, "over_stopped").await;
    let revision = f
        .domain
        .shared_run_control(&f.outsider.p, &a.id)
        .await
        .unwrap()
        .revision;
    for (command, revision, mode) in [
        ("over_pause", revision, "paused"),
        ("over_resume", revision + 1, "running"),
    ] {
        f.domain
            .change_shared_run_control(
                &f.outsider.p,
                &f.policy,
                &a.id,
                intake_tests::change(command, revision, mode),
                &m.gateway,
            )
            .await
            .unwrap();
    }
    let stopped = |again: bool| json!(["cancelled", "explicit_stop", "explicit_stop", again]);
    let read = async || status_of(&f, &room, &f.outsider.p, "$over_stopped").await;
    assert_eq!(read().await, stopped(true));
    retain(&f, &r, &m, "over_waits").await;
    let late = work::message(&f, &r, "over_arrived").await;
    // The allocation that the reservation stands on ends.
    let end = allocation_ends(&f, &r, db_now(&f).await - 1).await;
    assert_eq!(read().await, stopped(false));
    f.domain
        .route_shared_event(&f.policy, &late, received(&f).await, &m.gateway)
        .await
        .unwrap();
    assert_eq!(
        status_of(&f, &room, &f.outsider.p, "$over_arrived").await,
        json!([
            "blocked",
            "assignment_authority_changed",
            "assignment_authority_changed",
            false
        ])
    );
    assert!(
        f.domain
            .poll_shared_demand(&f.owner.p, &f.policy, SharedDemandPollInput::default())
            .await
            .unwrap()
            .demand
            .is_none(),
        "the poll passes over the Agent"
    );
    allocation_ends(&f, &r, end).await;
    assert_eq!(read().await, stopped(true));
    assert_eq!(demand(&f).await.offer.event_id, "$over_waits");
    // A computer that says its ledger is new ends what the old one held.
    f.domain
        .declare_executor_ledger(
            &f.owner.p,
            &f.policy,
            crate::management_agent_executor_types::ExecutorLedgerInput {
                ledger_id: "ab".repeat(32),
                fresh: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(read().await, stopped(false));
}

/// An Agent that the budget queue cannot offer a message for now does not
/// hold back the other Agents: the poll passes over it, as the v2 poll does,
/// and offers the next Agent's message.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn budget_poll_passes_over_an_agent_it_cannot_offer_for() {
    let (mut f, r, admin, a, m) = Box::pin(setup()).await;
    f.policy = f
        .policy
        .clone()
        .with_agent_budget_deltas(true)
        .with_shared_budget_execution(true);
    let (d, _) = qualify(&f).await;
    attempts::stop(&f, &d, 201).await;
    let (second, b) = Box::pin(work::another_assignment(&f, &r, &admin, &m, 2)).await;
    let runtime = shared_poll(&f).await;
    assert_eq!(runtime.command.assignment_id, b.id);
    save(&f, &runtime, "qualified", 310).await.unwrap();
    attempts::stop(&f, &runtime, 311).await;
    retain(&f, &r, &m, "passed_a").await;
    retain(&f, &second, &m, "passed_b").await;
    budget_tests::apply_delta(&f, &r, &admin, 25, 330).await;
    budget_tests::apply_delta(&f, &second, &admin, 25, 340).await;
    // The poll goes by assignment id. The first Agent's reservation is
    // withdrawn, so no message can be offered for it.
    let (first, other) = if a.id < b.id {
        (&r, "$passed_b")
    } else {
        (&second, "$passed_a")
    };
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("UPDATE hagency_agent_v1.management_agent_intents SET state='fenced' WHERE request_id=$1 AND state<>'fenced'")
        .bind::<Text, _>(&first.id)
        .execute(&mut db)
        .await
        .unwrap();
    let offered = f
        .domain
        .poll_shared_budget_demand(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .demand
        .expect("the other Agent's message is offered");
    assert_eq!(offered.offer.event_id, other);
}

/// The budget queue passes over the messages it can never offer: one that
/// was blocked when it arrived, and one whose room binding is gone. The
/// latter reads as ended as soon as it is read, and the same once a poll has
/// recorded its end.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn budget_queue_passes_over_messages_it_can_never_offer() {
    let (mut f, r, admin, a, m) = Box::pin(setup()).await;
    f.policy = f
        .policy
        .clone()
        .with_agent_budget_deltas(true)
        .with_shared_budget_execution(true);
    let (d, _) = qualify(&f).await;
    attempts::stop(&f, &d, 201).await;
    let room = work::message(&f, &r, "scope").await.room_id;
    // Blocked when it arrived: the reservation's allocation had ended. Its
    // end is moved back before anything reads the Agent's room membership.
    let arrived = work::message(&f, &r, "never_arrived").await;
    let end = allocation_ends(&f, &r, db_now(&f).await - 1).await;
    f.domain
        .route_shared_event(&f.policy, &arrived, received(&f).await, &m.gateway)
        .await
        .unwrap();
    allocation_ends(&f, &r, end).await;
    retain(&f, &r, &m, "never_room").await;
    binding_left(&f, &a, "$never_room").await;
    retain(&f, &r, &m, "never_next").await;
    let gone = json!([
        "cancelled",
        "room_authority_changed",
        "room_authority_changed",
        true
    ]);
    assert_eq!(
        status_of(&f, &room, &f.outsider.p, "$never_room").await,
        gone
    );
    budget_tests::apply_delta(&f, &r, &admin, 25, 230).await;
    let offered = f
        .domain
        .poll_shared_budget_demand(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .demand
        .expect("the next message is offered");
    assert_eq!(offered.offer.event_id, "$never_next");
    assert_eq!(
        status_of(&f, &room, &f.outsider.p, "$never_arrived").await,
        json!([
            "blocked",
            "assignment_authority_changed",
            "assignment_authority_changed",
            true
        ])
    );
    // The v2 poll records the end that the status read.
    f.domain
        .poll_shared_demand(&f.owner.p, &f.policy, SharedDemandPollInput::default())
        .await
        .unwrap();
    let history = f
        .domain
        .shared_intake_history(
            &f.outsider.p,
            &a.id,
            crate::management_shared_intake_types::SharedIntakeQuery { after: None },
        )
        .await
        .unwrap();
    assert!(
        history
            .items
            .iter()
            .any(|i| i.event_id == "$never_room" && i.state == "cancelled")
    );
    assert_eq!(
        status_of(&f, &room, &f.outsider.p, "$never_room").await,
        gone
    );
}

/// A block on usage under an applied budget ends the message at once, as it
/// does without one. The budget poll records that end as `head_changed`, the
/// end every computer keeps of this queue, also once the message's time is
/// over, and offers the next message; the block keeps its reason, which the
/// status reads as the end from the moment the block is recorded, and keeps
/// when a stop ends the intake later. Its sender is not offered to send it
/// again: a copy would be blocked the same way, since this Agent has no
/// periods to turn.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_block_on_usage_ends_the_message_in_the_budget_queue_at_once() {
    use crate::management_shared_budget_types::{
        SharedBudgetDemandBlockInput, SharedBudgetDemandStatus,
    };
    let (mut f, r, admin, a, m) = Box::pin(setup()).await;
    f.policy = f
        .policy
        .clone()
        .with_agent_budget_deltas(true)
        .with_shared_budget_execution(true);
    let (d, _) = qualify(&f).await;
    attempts::stop(&f, &d, 201).await;
    for id in ["usage_first", "usage_second", "usage_next"] {
        retain(&f, &r, &m, id).await;
    }
    budget_tests::apply_delta(&f, &r, &admin, 25, 230).await;
    let room = work::message(&f, &r, "scope").await.room_id;
    let poll = async || {
        f.domain
            .poll_shared_budget_demand(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .demand
    };
    let block = async |d: &SharedBudgetDemandStatus| {
        let blocked = f
            .domain
            .block_shared_budget_demand(
                &f.owner.p,
                &d.offer.demand_id,
                SharedBudgetDemandBlockInput {
                    demand_digest: d.demand_digest.clone(),
                    expected_control_revision: d.offer.control_revision,
                    original_block: d.original_block.clone(),
                    execution_budget: d.execution_budget.clone(),
                    reason: "usage_unrepresentable".into(),
                    budget: None,
                },
            )
            .await
            .unwrap();
        // The answer that the computer checks names the block.
        assert_eq!(blocked.state, "usage_unrepresentable");
    };
    // It reads as cancelled, with its cause as its end and no other reason:
    // Hagency Desktop 0.5.0-rc.19 reads the reason `usage_unrepresentable`
    // as a wait for usage to be confirmed, and `cancelled` as an end.
    let ended = json!(["cancelled", null, "usage_unrepresentable", false]);
    let first = poll().await.expect("the oldest message is offered");
    assert_eq!(first.offer.event_id, "$usage_first");
    block(&first).await;
    // Ended once the block is recorded, before any poll, whatever its time.
    assert_eq!(
        status_of(&f, &room, &f.outsider.p, "$usage_first").await,
        ended
    );
    f.domain
        .set_management_test_clock(db_now(&f).await + 86_400_000 + 1_000)
        .await
        .unwrap();
    let late = status_of(&f, &room, &f.outsider.p, "$usage_first").await;
    f.domain.reset_management_test_clock().await.unwrap();
    assert_eq!(late, ended);
    let second = poll().await.expect("the next message is offered");
    assert_eq!(second.offer.event_id, "$usage_second");
    // Blocked on usage, and its time over before a poll reads it: the poll
    // records the same end, and offers the next message.
    block(&second).await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(&format!(
        "ALTER TABLE hagency_agent_v1.management_shared_intake DISABLE TRIGGER USER;\
         UPDATE hagency_agent_v1.management_shared_intake SET expires_at_ms=(extract(epoch from clock_timestamp())*1000)::bigint-1 WHERE assignment_id='{id}' AND event_id='$usage_second';\
         ALTER TABLE hagency_agent_v1.management_shared_intake ENABLE TRIGGER USER",
        id = a.id
    ))
    .await
    .unwrap();
    let next = poll().await.expect("the message after them is offered");
    assert_eq!(next.offer.event_id, "$usage_next");
    for blocked in [&first, &second] {
        let recorded = sql_query("SELECT t.reason||' '||b.reason AS payload FROM hagency_agent_v1.management_shared_budget_demand_terminals t JOIN hagency_agent_v1.management_shared_budget_demand_blocks b ON b.demand_id=t.demand_id WHERE t.demand_id=$1")
            .bind::<Text, _>(&blocked.offer.demand_id)
            .get_result::<Payload>(&mut db)
            .await
            .unwrap()
            .payload;
        assert_eq!(recorded, "head_changed usage_unrepresentable");
        let kept = f
            .domain
            .recover_shared_budget_demand(
                &f.owner.p,
                &blocked.offer.demand_id,
                SharedDemandRecoverInput {
                    demand_digest: blocked.demand_digest.clone(),
                    retries: false,
                    reoffers: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(kept.state, "head_changed");
    }
    for reader in [&f.outsider.p, &f.owner.p] {
        for event in ["$usage_first", "$usage_second"] {
            assert_eq!(status_of(&f, &room, reader, event).await, ended, "{event}");
        }
    }
    assert_eq!(
        status_of(&f, &room, &f.outsider.p, "$usage_next").await,
        json!(["pending", null, null, false])
    );
    // A stop ends the message that waits, and its sender may send it again
    // once the Agent runs; the ended ones keep their end.
    let revision = f
        .domain
        .shared_run_control(&f.outsider.p, &a.id)
        .await
        .unwrap()
        .revision;
    for (command, revision, mode) in [
        ("usage_pause", revision, "paused"),
        ("usage_resume", revision + 1, "running"),
    ] {
        f.domain
            .change_shared_run_control(
                &f.outsider.p,
                &f.policy,
                &a.id,
                intake_tests::change(command, revision, mode),
                &m.gateway,
            )
            .await
            .unwrap();
    }
    assert_eq!(
        status_of(&f, &room, &f.outsider.p, "$usage_next").await,
        json!(["cancelled", "explicit_stop", "explicit_stop", true])
    );
    for event in ["$usage_first", "$usage_second"] {
        assert_eq!(
            status_of(&f, &room, &f.outsider.p, event).await,
            ended,
            "{event}"
        );
    }
}

/// Two Agents' attempts, issued with their start windows already over, and a
/// test rule that refuses to stop the one a sweep takes first (it goes by
/// id). Returns that attempt and the other one.
async fn one_attempt_refuses_its_stop(
    f: &Fixture,
    r: &ManagedAgentRequest,
    admin: &Actor,
    a: &PendingManagedAssignment,
    m: &MatrixFixture,
) -> (String, String) {
    let (first, _) = qualify(f).await;
    let stop = attempts::stop(f, &first, 201).await;
    let one = issue_lapsed(f, m, attempts::start(&first, &stop)).await;
    let (_, b) = Box::pin(work::another_assignment(f, r, admin, m, 2)).await;
    let second = shared_poll(f).await;
    assert_eq!(second.command.assignment_id, b.id);
    save(f, &second, "qualified", 310).await.unwrap();
    let stop = attempts::stop(f, &second, 311).await;
    let two = issue_lapsed(f, m, attempts::start(&second, &stop)).await;
    assert_eq!(one.command.assignment_id, a.id);
    let mut ids = [one.command.command_id, two.command.command_id];
    ids.sort();
    let [refused, other] = ids;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(&format!(
        "CREATE FUNCTION hagency_agent_v1.fixture_refuse_stop() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'fixture_refuse_stop'; END; $$;\
         CREATE TRIGGER fixture_refuse_stop BEFORE UPDATE ON hagency_agent_v1.management_shared_runtimes FOR EACH ROW WHEN (OLD.id='{refused}' AND NEW.state='stopped') EXECUTE FUNCTION hagency_agent_v1.fixture_refuse_stop()"
    ))
    .await
    .unwrap();
    (refused, other)
}
async fn allow_every_stop(f: &Fixture) {
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute("DROP TRIGGER fixture_refuse_stop ON hagency_agent_v1.management_shared_runtimes;DROP FUNCTION hagency_agent_v1.fixture_refuse_stop()")
        .await
        .unwrap();
}

/// Nor does such an attempt hold back its computer's attempt poll, which
/// first gives up that computer's due attempts in its own transaction: the
/// poll stops the other attempt and is answered, and a later poll stops the
/// first once it can.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn attempt_poll_goes_on_past_an_attempt_it_cannot_stop() {
    let (mut f, r, admin, a, m) = Box::pin(prepared()).await;
    f.policy = f.policy.clone().with_shared_successors(true);
    let (refused, other) = one_attempt_refuses_its_stop(&f, &r, &admin, &a, &m).await;
    let due = db_now(&f).await + 180_000 + 1_000;
    f.domain.set_management_test_clock(due).await.unwrap();
    let poll = async || {
        f.domain
            .poll_shared_attempt(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .map(|_| ())
    };
    let polled = poll().await;
    let states = (
        runtime_state(&f, &other).await.0,
        runtime_state(&f, &refused).await.0,
    );
    allow_every_stop(&f).await;
    assert!(polled.is_ok(), "the poll is answered: {:?}", polled.err());
    assert_eq!(
        states.0, "stopped",
        "the other attempt is stopped all the same"
    );
    assert_ne!(states.1, "stopped");
    poll().await.unwrap();
    assert_eq!(runtime_state(&f, &refused).await.0, "stopped");
    f.domain.reset_management_test_clock().await.unwrap();
}

/// The membership worker's pass counts as failed when the time bound cannot
/// stop an attempt (`shared_attempt_timeouts_failed` in worker health). The
/// line it logs cannot be read by a test: no log capture is set up.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn worker_health_reports_an_attempt_the_time_bound_cannot_stop() {
    let (mut f, r, admin, a, m) = Box::pin(prepared()).await;
    f.policy = f.policy.clone().with_shared_successors(true);
    one_attempt_refuses_its_stop(&f, &r, &admin, &a, &m).await;
    let due = db_now(&f).await + 180_000 + 1_000;
    f.domain.set_management_test_clock(due).await.unwrap();
    let runtime = crate::worker_runtime::WorkerRuntime::default();
    let worker = crate::workers::start_cleanup_controlled(
        f.domain.clone(),
        m.gateway.clone(),
        m.matrix.clone(),
        Some(f.policy.clone()),
        runtime.clone(),
    );
    let failed = tokio::time::timeout(std::time::Duration::from_secs(12), async {
        loop {
            let health = serde_json::to_value(runtime.health()).unwrap();
            if health["queues"].as_array().unwrap().iter().any(|q| {
                q["name"] == "membership" && q["error"] == "shared_attempt_timeouts_failed"
            }) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await;
    worker.abort();
    let _ = worker.await;
    allow_every_stop(&f).await;
    f.domain.reset_management_test_clock().await.unwrap();
    assert!(failed.is_ok(), "the membership pass reports the failure");
}

/// Issue `input` with its start window already over in real time, so that it
/// is due for the time bound once the grace has passed.
async fn issue_lapsed(
    f: &Fixture,
    m: &MatrixFixture,
    input: SharedAttemptStartInput,
) -> SharedAttemptDelivery {
    f.domain
        .set_management_test_clock(db_now(f).await - 31_000)
        .await
        .unwrap();
    let issued = f
        .domain
        .start_shared_attempt(&f.owner.p, &f.policy, input, &m.gateway)
        .await;
    f.domain.reset_management_test_clock().await.unwrap();
    issued.unwrap()
}

/// An attempt the time bound cannot stop does not hold back another one: the
/// sweep stops the other, fails the pass, and stops the first once it can.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn sweep_goes_on_past_an_attempt_it_cannot_stop() {
    let (mut f, r, admin, a, m) = Box::pin(prepared()).await;
    f.policy = f.policy.clone().with_shared_successors(true);
    let (refused, other) = one_attempt_refuses_its_stop(&f, &r, &admin, &a, &m).await;
    let due = db_now(&f).await + 180_000 + 1_000;
    f.domain.set_management_test_clock(due).await.unwrap();
    let swept = f.domain.sweep_shared_attempt_timeouts().await;
    let states = (
        runtime_state(&f, &other).await.0,
        runtime_state(&f, &refused).await.0,
    );
    allow_every_stop(&f).await;
    assert!(
        swept.is_err(),
        "the pass reports the attempt it could not stop"
    );
    assert_eq!(
        states.0, "stopped",
        "the other attempt is stopped all the same"
    );
    assert_ne!(states.1, "stopped");
    f.domain.sweep_shared_attempt_timeouts().await.unwrap();
    assert_eq!(runtime_state(&f, &refused).await.0, "stopped");
    f.domain.reset_management_test_clock().await.unwrap();
}

/// Nor does such an attempt hold back a message given back whose wait is
/// over: the sweep ends that message all the same, and reports the attempt.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn sweep_ends_a_message_given_back_past_an_attempt_it_cannot_stop() {
    let (f, r, admin, _a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "swept_given_back").await;
    let (lost, issued, first, _) = given(&f, &m, &d, &stopped, true).await;
    record(&f, &issued, attempts::result(&issued, "stopped", 220))
        .await
        .unwrap();
    assert_eq!(released(&f, &first.id).await, 1);
    // Another Agent has an attempt that the time bound cannot stop.
    let (_, b) = Box::pin(work::another_assignment(&f, &r, &admin, &m, 2)).await;
    let second = shared_poll(&f).await;
    assert_eq!(second.command.assignment_id, b.id);
    save(&f, &second, "qualified", 310).await.unwrap();
    let stop = attempts::stop(&f, &second, 311).await;
    let refused = issue_lapsed(&f, &m, attempts::start(&second, &stop))
        .await
        .command
        .command_id;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(&format!(
        "CREATE FUNCTION hagency_agent_v1.fixture_refuse_stop() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'fixture_refuse_stop'; END; $$;\
         CREATE TRIGGER fixture_refuse_stop BEFORE UPDATE ON hagency_agent_v1.management_shared_runtimes FOR EACH ROW WHEN (OLD.id='{refused}' AND NEW.state='stopped') EXECUTE FUNCTION hagency_agent_v1.fixture_refuse_stop()"
    ))
    .await
    .unwrap();
    // Past both the attempt's grace and the message's bound.
    let at = (db_now(&f).await + 180_000 + 1_000)
        .max(issued.command.expires_at_ms + 30_000 + 180_000 + 180_000);
    f.domain.set_management_test_clock(at).await.unwrap();
    let swept = f.domain.sweep_shared_attempt_timeouts().await;
    let (payload, state) = (
        block_payload(&f, &lost.offer.demand_id).await,
        runtime_state(&f, &refused).await.0,
    );
    db.batch_execute("DROP TRIGGER fixture_refuse_stop ON hagency_agent_v1.management_shared_runtimes;DROP FUNCTION hagency_agent_v1.fixture_refuse_stop()")
        .await
        .unwrap();
    f.domain.reset_management_test_clock().await.unwrap();
    assert!(
        swept.is_err(),
        "the pass reports the attempt it could not stop"
    );
    assert_ne!(state, "stopped");
    // Its stop came on the plain route, with no request for a retry: the
    // sweep records what the next poll would (`demands::lapse`), and so the
    // cause is that one, not the wait's.
    assert_eq!(
        payload.as_deref(),
        Some("\"retry_not_requested\""),
        "the message given back ends all the same"
    );
    assert_eq!(recovered(&f, &lost).await.state, "head_changed");
}
/// The row that `reader` reads of `event` in `room`, whole.
async fn row_of(f: &Fixture, room: &str, reader: &Principal, event: &str) -> Value {
    let query = serde_json::from_value(json!({"roomId": room})).unwrap();
    let read = f.domain.shared_approvals(reader, query).await.unwrap();
    read["executions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["eventId"] == event)
        .cloned()
        .unwrap_or_else(|| panic!("{event} is among the reader's newest messages"))
}

/// Whether `reader` may send `event` again, and why not when only its Agent
/// stands in the way.
async fn offer_of(f: &Fixture, room: &str, reader: &Principal, event: &str) -> Value {
    let row = row_of(f, room, reader, event).await;
    // What the answer is worked out from stays on the server.
    for kept in [
        "fromViewer",
        "agentAvailable",
        "agentRuns",
        "copyCanRun",
        "allowanceSpent",
        "agentRetired",
        "noPeriod",
    ] {
        assert!(row.get(kept).is_none(), "{kept}");
    }
    json!([row["canSendAgain"], row["notOfferedBecause"]])
}

/// A message that ended without a turn tells its sender why it is not
/// offered when nothing but its Agent stands in the way: the Agent does not
/// run, it cannot serve a new message, or the status has no Matrix ID to name
/// it by. In the last case it is not offered at all, as the client could not
/// say which Agent to send it to. Nobody else is told, and a message that
/// still waits says nothing.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_message_not_offered_for_its_agent_says_why() {
    let (f, r, _admin, a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    attempts::stop(&f, &d, 201).await;
    let room = work::message(&f, &r, "scope").await.room_id;
    retain(&f, &r, &m, "why_ended").await;
    let read = async |reader: &Principal| offer_of(&f, &room, reader, "$why_ended").await;
    let said = |again: bool, why: Option<&str>| json!([again, why]);
    assert_eq!(read(&f.outsider.p).await, said(false, None), "it waits");
    let revision = f
        .domain
        .shared_run_control(&f.outsider.p, &a.id)
        .await
        .unwrap()
        .revision;
    let control = async |command: &str, revision: i64, mode: &str| {
        f.domain
            .change_shared_run_control(
                &f.outsider.p,
                &f.policy,
                &a.id,
                intake_tests::change(command, revision, mode),
                &m.gateway,
            )
            .await
            .unwrap();
    };
    // Stopped while it waited: it has ended, and the Agent does not run.
    control("why_pause", revision, "paused").await;
    assert_eq!(
        read(&f.outsider.p).await,
        said(false, Some("agent_stopped"))
    );
    assert_eq!(read(&f.owner.p).await, said(false, None), "not its sender");
    control("why_resume", revision + 1, "running").await;
    assert_eq!(read(&f.outsider.p).await, said(true, None));
    // The Agent runs, but its reservation's time is over.
    let end = allocation_ends(&f, &r, db_now(&f).await - 1).await;
    assert_eq!(
        read(&f.outsider.p).await,
        said(false, Some("agent_unavailable"))
    );
    assert_eq!(read(&f.owner.p).await, said(false, None), "not its sender");
    allocation_ends(&f, &r, end).await;
    assert_eq!(read(&f.outsider.p).await, said(true, None));
    // No Matrix ID for the Agent: the row cannot name it.
    let hide = async |from: &str, to: &str| {
        let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
        db.batch_execute(&format!(
            "SET session_replication_role=replica;\
             UPDATE hagency_agent_v1.management_agent_matrix SET assignment_id='{to}' WHERE assignment_id='{from}';\
             SET session_replication_role=origin"
        ))
        .await
        .unwrap();
    };
    let hidden = format!("{}_hidden", a.id);
    hide(&a.id, &hidden).await;
    let unnamed = row_of(&f, &room, &f.outsider.p, "$why_ended").await;
    hide(&hidden, &a.id).await;
    assert_eq!(unnamed["agentMxid"], Value::Null);
    assert_eq!(
        json!([unnamed["canSendAgain"], unnamed["notOfferedBecause"]]),
        said(false, Some("agent_unnamed"))
    );
    assert_eq!(read(&f.outsider.p).await, said(true, None));
}

/// The status says that a message's 24 hours are over only one claim window
/// after they are. A poll binds a message only while its own clock is before
/// that end, and commits within the claim window of reading it; so a message
/// whose sender is offered to send it again is one no poll can still run. An
/// end that a poll recorded reads at once: nothing binds a message after it.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_message_reads_as_expired_one_claim_window_after_its_time() {
    use crate::identity::CLAIM_WINDOW_MS;
    let (f, r, _admin, a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    attempts::stop(&f, &d, 201).await;
    let room = work::message(&f, &r, "scope").await.room_id;
    let received = retain(&f, &r, &m, "margin_waits").await;
    // Its time ends a millisecond after it arrived.
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(&format!(
        "ALTER TABLE hagency_agent_v1.management_shared_intake DISABLE TRIGGER USER;\
         UPDATE hagency_agent_v1.management_shared_intake SET expires_at_ms=received_at_ms+1 WHERE assignment_id='{id}' AND event_id='$margin_waits';\
         ALTER TABLE hagency_agent_v1.management_shared_intake ENABLE TRIGGER USER",
        id = a.id
    ))
    .await
    .unwrap();
    let ends = received + 1;
    let read_at = async |at: i64| {
        f.domain.set_management_test_clock(at).await.unwrap();
        let read = status_of(&f, &room, &f.outsider.p, "$margin_waits").await;
        f.domain.reset_management_test_clock().await.unwrap();
        read
    };
    let waits = json!(["pending", null, null, false]);
    let expired = json!(["expired", "event_expired", "event_expired", true]);
    assert_eq!(
        read_at(ends + CLAIM_WINDOW_MS - 1).await,
        waits,
        "within the claim window"
    );
    assert_eq!(
        read_at(ends + CLAIM_WINDOW_MS).await,
        expired,
        "a claim window after"
    );
    // Recorded by a poll, the end reads at once.
    assert_eq!(read_at(ends).await, waits);
    assert!(
        f.domain
            .poll_shared_demand(&f.owner.p, &f.policy, SharedDemandPollInput::default())
            .await
            .unwrap()
            .demand
            .is_none(),
        "the poll offers no message whose time is over"
    );
    assert_eq!(read_at(ends).await, expired, "recorded by the poll");
}

/// A message to two Agents is listed with both of its rows or not at all:
/// the status lists the reader's 16 newest messages, not 16 rows, so no
/// message is listed, nor offered, for only some of its Agents.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn chat_status_lists_each_message_with_all_of_its_agents() {
    let (f, r, admin, _a, m) = Box::pin(setup()).await;
    let (second, _b) = Box::pin(work::another_assignment(&f, &r, &admin, &m, 2)).await;
    let mut both = work::message(&f, &r, "cut_both").await;
    let other = work::message(&f, &second, "cut_other").await;
    assert_eq!(other.room_id, both.room_id, "one room");
    both.mentioned_mxids.extend(other.mentioned_mxids);
    f.domain
        .route_shared_event(&f.policy, &both, received(&f).await, &m.gateway)
        .await
        .unwrap();
    for n in 0..15 {
        retain(&f, &r, &m, &format!("cut_one_{n:02}")).await;
    }
    let listed = async |reader: &Principal| {
        let query = serde_json::from_value(json!({"roomId": both.room_id})).unwrap();
        let read = f.domain.shared_approvals(reader, query).await.unwrap();
        let events: Vec<String> = read["executions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["eventId"].as_str().unwrap().to_owned())
            .collect();
        let mut messages = events.clone();
        messages.dedup();
        (
            messages.len(),
            events.iter().filter(|e| *e == "$cut_both").count(),
        )
    };
    for reader in [&f.outsider.p, &f.owner.p] {
        assert_eq!(listed(reader).await, (16, 2), "both rows of the oldest");
    }
    retain(&f, &r, &m, "cut_one_15").await;
    for reader in [&f.outsider.p, &f.owner.p] {
        assert_eq!(listed(reader).await, (16, 0), "neither row");
    }
}

/// What `reader` reads of `event` once the database's clock is `at`.
async fn status_at(f: &Fixture, room: &str, reader: &Principal, event: &str, at: i64) -> Value {
    f.domain.set_management_test_clock(at).await.unwrap();
    let read = status_of(f, room, reader, event).await;
    f.domain.reset_management_test_clock().await.unwrap();
    read
}

/// What `reader` is offered of `event` once the database's clock is `at`.
async fn offer_at(f: &Fixture, room: &str, reader: &Principal, event: &str, at: i64) -> Value {
    f.domain.set_management_test_clock(at).await.unwrap();
    let read = offer_of(f, room, reader, event).await;
    f.domain.reset_management_test_clock().await.unwrap();
    read
}

/// Without an applied budget, a message blocked on allowance is offered
/// again only where a copy could have the allowance. While the Agent's known
/// use in its period still covers its reservation's tokens, a copy would be
/// blocked the same way, and end the same way a day later, so the message
/// is not offered once its time is over, and its sender reads why
/// (`allowance_spent`). It is offered while that use is below them, as when
/// the computer blocked it on tokens its work still held, and once a budget
/// has been applied.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_spent_allowance_without_a_budget_offers_no_copy() {
    use crate::identity::CLAIM_WINDOW_MS;
    let (mut f, r, admin, a, m) = Box::pin(setup()).await;
    let (d, activity) = qualify(&f).await;
    retain(&f, &r, &m, "spent_work").await;
    let w = f
        .domain
        .poll_shared_work(
            &f.owner.p,
            &f.policy,
            activity.authority.clone(),
            &m.gateway,
        )
        .await
        .unwrap()
        .unwrap();
    let input = SharedWorkInput {
        authority: activity.authority,
        work_id: w.id.clone(),
        work_digest: allocation_digest(&w).unwrap(),
    };
    f.domain
        .acknowledge_shared_work(&f.owner.p, &f.policy, input.clone(), &m.gateway)
        .await
        .unwrap();
    assert!(
        f.domain
            .start_current_work(&f.owner.p, &f.policy, input, &m.gateway)
            .await
            .unwrap()
            .newly_started
    );
    // The work uses exactly the reservation's tokens.
    let tokens = d.command.reserve_command.requested_tokens;
    let t = work::ticket(&f, &d, &w).await;
    let mut result = work::outcome(&d, &w, &t, 211, "completed");
    result.receipt.known_consumed_tokens = tokens;
    result.receipt.retained_tokens = Some(tokens);
    f.domain
        .record_shared_work_result(&f.owner.p, &f.policy, &w.id, result)
        .await
        .unwrap();
    attempts::stop(&f, &d, 212).await;
    let room = work::message(&f, &r, "scope").await.room_id;
    let received = retain(&f, &r, &m, "spent_blocked").await;
    assert!(
        f.domain
            .poll_shared_demand(&f.owner.p, &f.policy, SharedDemandPollInput::default())
            .await
            .unwrap()
            .demand
            .is_none(),
        "blocked on allowance"
    );
    assert_eq!(
        status_of(&f, &room, &f.outsider.p, "$spent_blocked").await,
        json!(["blocked", "budget_blocked", null, false])
    );
    assert_eq!(
        offer_of(&f, &room, &f.outsider.p, "$spent_blocked").await,
        json!([false, null]),
        "it still waits"
    );
    // Its time ends a millisecond after it arrived.
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(&format!(
        "ALTER TABLE hagency_agent_v1.management_shared_intake DISABLE TRIGGER USER;\
         UPDATE hagency_agent_v1.management_shared_intake SET expires_at_ms=received_at_ms+1 WHERE assignment_id='{id}' AND event_id='$spent_blocked';\
         ALTER TABLE hagency_agent_v1.management_shared_intake ENABLE TRIGGER USER",
        id = a.id
    ))
    .await
    .unwrap();
    let over = received + 1 + CLAIM_WINDOW_MS;
    let ended = |again: bool| json!(["expired", "event_expired", "event_expired", again]);
    assert_eq!(
        status_at(&f, &room, &f.outsider.p, "$spent_blocked", over).await,
        ended(false),
        "the known use covers the reservation"
    );
    // This Agent has no periods: only a budget can lift the block.
    let spent = json!([false, "allowance_spent_no_period"]);
    assert_eq!(
        offer_at(&f, &room, &f.outsider.p, "$spent_blocked", over).await,
        spent
    );
    // The same while its end is a claim window away, when the message
    // still waits.
    assert_eq!(
        offer_at(&f, &room, &f.outsider.p, "$spent_blocked", over - 1).await,
        json!([false, null])
    );
    // As if the computer had blocked it on tokens its work still held: the
    // known use is below the reservation's tokens.
    let known = async |db: &mut AsyncPgConnection, used: i64| {
        db.batch_execute(&format!(
            "ALTER TABLE hagency_agent_v1.management_shared_work DISABLE TRIGGER USER;\
             UPDATE hagency_agent_v1.management_shared_work SET known_consumed_tokens={used},retained_tokens={used} WHERE id='{id}';\
             ALTER TABLE hagency_agent_v1.management_shared_work ENABLE TRIGGER USER",
            id = w.id
        ))
        .await
        .unwrap();
    };
    known(&mut db, tokens - 1).await;
    assert_eq!(
        status_at(&f, &room, &f.outsider.p, "$spent_blocked", over).await,
        ended(true),
        "a token is left"
    );
    assert_eq!(
        offer_at(&f, &room, &f.outsider.p, "$spent_blocked", over).await,
        json!([true, null])
    );
    known(&mut db, tokens).await;
    assert_eq!(
        status_at(&f, &room, &f.outsider.p, "$spent_blocked", over).await,
        ended(false)
    );
    assert_eq!(
        offer_at(&f, &room, &f.outsider.p, "$spent_blocked", over).await,
        spent
    );
    assert_eq!(
        status_at(&f, &room, &f.owner.p, "$spent_blocked", over).await,
        ended(false),
        "never to the owner"
    );
    assert_eq!(
        offer_at(&f, &room, &f.owner.p, "$spent_blocked", over).await,
        json!([false, null]),
        "nor why"
    );
    // An encrypted message to the Agent that was never admitted, whose day
    // is over, meets the same allowance if it is about the Agent: a copy
    // would be blocked before it is offered.
    let mut sealed = work::message(&f, &r, "spent_sealed").await;
    sealed.body = String::new();
    sealed.mentioned_mxids = Default::default();
    sealed.encrypted = true;
    f.domain
        .route_shared_event(&f.policy, &sealed, now_ms(), &m.gateway)
        .await
        .unwrap();
    sql_query("UPDATE hagency_agent_v1.management_shared_e2ee_candidates SET received_at_ms=$1 WHERE event_id='$spent_sealed'")
        .bind::<BigInt, _>(received - 86_400_000)
        .execute(&mut db)
        .await
        .unwrap();
    let candidate = async |reader: &Principal| {
        f.domain.set_management_test_clock(over).await.unwrap();
        let row = row_of(&f, &room, reader, "$spent_sealed").await;
        f.domain.reset_management_test_clock().await.unwrap();
        json!([
            row["canSendAgain"],
            row["canSendAgainIfMentioned"],
            row["ifMentioned"]["state"],
            row["ifMentioned"]["notOfferedBecause"]
        ])
    };
    assert_eq!(
        candidate(&f.outsider.p).await,
        json!([false, false, "expired", "allowance_spent_no_period"])
    );
    assert_eq!(
        candidate(&f.owner.p).await,
        json!([false, false, "expired", null])
    );
    known(&mut db, tokens - 1).await;
    assert_eq!(
        candidate(&f.outsider.p).await,
        json!([false, true, "expired", null]),
        "a token is left"
    );
    known(&mut db, tokens).await;
    // Whatever its Agent, here one the row cannot name: a copy would wait
    // for the same allowance wherever it went.
    let hide = async |db: &mut AsyncPgConnection, from: &str, to: &str| {
        db.batch_execute(&format!(
            "SET session_replication_role=replica;\
             UPDATE hagency_agent_v1.management_agent_matrix SET assignment_id='{to}' WHERE assignment_id='{from}';\
             SET session_replication_role=origin"
        ))
        .await
        .unwrap();
    };
    let hidden = format!("{}_hidden", a.id);
    hide(&mut db, &a.id, &hidden).await;
    let unnamed = offer_at(&f, &room, &f.outsider.p, "$spent_blocked", over).await;
    hide(&mut db, &hidden, &a.id).await;
    assert_eq!(unnamed, spent, "not agent_unnamed");
    // An Agent with periods reads that the turn of its period lifts the block
    // as well. This one is given recurring terms whose current period holds
    // the message.
    let (calendar, _) = recurring_fixture_calendar(received as u64);
    sql_query("INSERT INTO hagency_agent_v1.management_agent_recurring_terms(request_id,calendar,renewal_mode) VALUES($1,$2,'owner')")
        .bind::<Text, _>(&r.id)
        .bind::<Text, _>(serde_json::to_string(&calendar).unwrap())
        .execute(&mut db)
        .await
        .unwrap();
    assert_eq!(
        offer_at(&f, &room, &f.outsider.p, "$spent_blocked", over).await,
        json!([false, "allowance_spent"]),
        "an Agent with periods"
    );
    db.batch_execute(&format!(
        "SET session_replication_role=replica;\
         DELETE FROM hagency_agent_v1.management_agent_recurring_terms WHERE request_id='{}';\
         SET session_replication_role=origin",
        r.id
    ))
    .await
    .unwrap();
    f.policy = f
        .policy
        .clone()
        .with_agent_budget_deltas(true)
        .with_shared_budget_execution(true);
    budget_tests::apply_delta(&f, &r, &admin, 25, 230).await;
    assert_eq!(
        status_at(&f, &room, &f.outsider.p, "$spent_blocked", over).await,
        ended(true),
        "a budget applied since"
    );
    assert_eq!(
        offer_at(&f, &room, &f.outsider.p, "$spent_blocked", over).await,
        json!([true, null])
    );
    // Its reservation fenced for good, the message that still waited for its
    // allowance has ended at once, and no copy can reach its Agent: that
    // comes before what its allowance would say.
    db.batch_execute(&format!(
        "UPDATE hagency_agent_v1.management_agent_intents SET state='fenced' WHERE request_id='{}'",
        r.id
    ))
    .await
    .unwrap();
    // Read before its time was over, as its time ends a millisecond after it
    // arrived.
    assert_eq!(
        status_at(&f, &room, &f.outsider.p, "$spent_blocked", received).await,
        json!([
            "blocked",
            "assignment_authority_changed",
            "assignment_authority_changed",
            false
        ])
    );
    for at in [received, over] {
        assert_eq!(
            offer_at(&f, &room, &f.outsider.p, "$spent_blocked", at).await,
            json!([false, "agent_retired"])
        );
    }
}

/// A spent allowance withholds the offer whatever ended the message, here a
/// stop: a copy would meet the same allowance, which blocks every message of
/// the Agent before it is offered (the demand poll's check of the Agent's
/// known use against its reservation's tokens), and the sender reads why. It
/// is offered once a token is left.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_spent_allowance_withholds_the_offer_whatever_ended_the_message() {
    let (f, r, _admin, a, m) = Box::pin(setup()).await;
    let (d, activity) = qualify(&f).await;
    retain(&f, &r, &m, "spent_first").await;
    let w = f
        .domain
        .poll_shared_work(
            &f.owner.p,
            &f.policy,
            activity.authority.clone(),
            &m.gateway,
        )
        .await
        .unwrap()
        .unwrap();
    let input = SharedWorkInput {
        authority: activity.authority,
        work_id: w.id.clone(),
        work_digest: allocation_digest(&w).unwrap(),
    };
    f.domain
        .acknowledge_shared_work(&f.owner.p, &f.policy, input.clone(), &m.gateway)
        .await
        .unwrap();
    f.domain
        .start_current_work(&f.owner.p, &f.policy, input, &m.gateway)
        .await
        .unwrap();
    // The work uses exactly the reservation's tokens.
    let tokens = d.command.reserve_command.requested_tokens;
    let t = work::ticket(&f, &d, &w).await;
    let mut result = work::outcome(&d, &w, &t, 211, "completed");
    result.receipt.known_consumed_tokens = tokens;
    result.receipt.retained_tokens = Some(tokens);
    f.domain
        .record_shared_work_result(&f.owner.p, &f.policy, &w.id, result)
        .await
        .unwrap();
    attempts::stop(&f, &d, 212).await;
    let room = work::message(&f, &r, "scope").await.room_id;
    // A message that waits is ended by a stop before any poll blocks it on
    // its allowance; then the Agent runs again.
    retain(&f, &r, &m, "spent_stopped").await;
    for (command, revision, mode) in [("stop_spent", 2, "paused"), ("run_spent", 3, "running")] {
        f.domain
            .change_shared_run_control(
                &f.outsider.p,
                &f.policy,
                &a.id,
                intake_tests::change(command, revision, mode),
                &m.gateway,
            )
            .await
            .unwrap();
    }
    assert_eq!(
        status_of(&f, &room, &f.outsider.p, "$spent_stopped").await,
        json!(["cancelled", "explicit_stop", "explicit_stop", false])
    );
    // This Agent has no periods: only a budget can lift it.
    assert_eq!(
        offer_of(&f, &room, &f.outsider.p, "$spent_stopped").await,
        json!([false, "allowance_spent_no_period"])
    );
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(&format!(
        "ALTER TABLE hagency_agent_v1.management_shared_work DISABLE TRIGGER USER;\
         UPDATE hagency_agent_v1.management_shared_work SET known_consumed_tokens={used},retained_tokens={used} WHERE id='{id}';\
         ALTER TABLE hagency_agent_v1.management_shared_work ENABLE TRIGGER USER",
        used = tokens - 1,
        id = w.id
    ))
    .await
    .unwrap();
    assert_eq!(
        offer_of(&f, &room, &f.outsider.p, "$spent_stopped").await,
        json!([true, null]),
        "a token is left"
    );
}

/// A row whose reply may not have reached the room says whether its reader
/// may review the Agent's original task records, by the rule of the review's
/// own list: for a project's Agent, its manager and the project's
/// administrator may, and the owner of the computer that runs it may not.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_reply_that_may_be_lost_says_who_may_review_a_project_agent() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (d, activity) = qualify(&f).await;
    retain(&f, &r, &m, "review_reply").await;
    let w = f
        .domain
        .poll_shared_work(
            &f.owner.p,
            &f.policy,
            activity.authority.clone(),
            &m.gateway,
        )
        .await
        .unwrap()
        .unwrap();
    let input = SharedWorkInput {
        authority: activity.authority,
        work_id: w.id.clone(),
        work_digest: allocation_digest(&w).unwrap(),
    };
    f.domain
        .acknowledge_shared_work(&f.owner.p, &f.policy, input.clone(), &m.gateway)
        .await
        .unwrap();
    assert!(
        f.domain
            .start_current_work(&f.owner.p, &f.policy, input, &m.gateway)
            .await
            .unwrap()
            .newly_started
    );
    let t = work::ticket(&f, &d, &w).await;
    f.domain
        .record_shared_work_result(
            &f.owner.p,
            &f.policy,
            &w.id,
            work::outcome(&d, &w, &t, 211, "completed"),
        )
        .await
        .unwrap();
    let room = work::message(&f, &r, "scope").await.room_id;
    let review = async |reader: &Principal| {
        let row = row_of(&f, &room, reader, "$review_reply").await;
        json!([row["state"], row.get("viewerCanReview")])
    };
    assert_eq!(
        review(&f.outsider.p).await,
        json!(["reply_pending", null]),
        "said only where the outcome is unknown"
    );
    // The send is cut off before its answer.
    let s = work::sender().await;
    s.drop_first
        .store(true, std::sync::atomic::Ordering::SeqCst);
    f.domain
        .send_shared_replies(&f.policy, &m.gateway, &s.matrix, &mut String::new())
        .await
        .unwrap();
    // The sender manages the project and administers it; the owner of the
    // computer does neither.
    assert_eq!(review(&f.outsider.p).await, json!(["reply_unknown", true]));
    assert_eq!(review(&f.owner.p).await, json!(["reply_unknown", false]));
    // The database holds a project's administrator to its manager, and so
    // to the Agent's manager when it was asked for. Were the Agent's manager
    // another, both would be told that they may review: the owner as the
    // Agent's manager, the sender as the project's administrator.
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(&format!(
        "ALTER TABLE hagency_agent_v1.management_agent_requests DISABLE TRIGGER USER;\
         UPDATE hagency_agent_v1.management_agent_requests SET manager_user_id='{owner}' WHERE id='{id}';\
         ALTER TABLE hagency_agent_v1.management_agent_requests ENABLE TRIGGER USER",
        owner = f.owner.p.user_id,
        id = r.id
    ))
    .await
    .unwrap();
    for reader in [&f.owner.p, &f.outsider.p] {
        assert_eq!(review(reader).await, json!(["reply_unknown", true]));
    }
}

/// Messages that wait, encrypted, for a daemon that can read them are listed
/// the same way as the others: the reader's 16 newest, each with every
/// Agent's row, so none is listed for only some of its Agents.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn chat_status_lists_whole_encrypted_messages_that_wait_for_a_daemon() {
    let (f, r, admin, _a, m) = Box::pin(setup()).await;
    let (_, second) = Box::pin(work::another_assignment(&f, &r, &admin, &m, 2)).await;
    f.domain
        .change_shared_run_control(
            &f.outsider.p,
            &f.policy,
            &second.id,
            intake_tests::change("arm_second", 1, "running"),
            &m.gateway,
        )
        .await
        .unwrap();
    // The owner's computer has not said that it can read them.
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query(
        "DELETE FROM hagency_agent_v1.management_shared_executor_protocols WHERE device_id=$1",
    )
    .bind::<Text, _>(f.owner.p.device_id.as_ref().unwrap())
    .execute(&mut db)
    .await
    .unwrap();
    let sealed = async |id: &str| {
        let mut event = work::message(&f, &r, id).await;
        event.body = String::new();
        event.mentioned_mxids = Default::default();
        event.encrypted = true;
        f.domain
            .route_shared_event(&f.policy, &event, now_ms(), &m.gateway)
            .await
            .unwrap();
        event.room_id
    };
    let mut room = String::new();
    for n in 0..16 {
        room = sealed(&format!("sealed_{n:02}")).await;
    }
    // Messages listed, rows listed, and rows of the oldest message.
    let listed = async |reader: &Principal| {
        let query = serde_json::from_value(json!({"roomId": room})).unwrap();
        let read = f.domain.shared_approvals(reader, query).await.unwrap();
        let rows = read["executions"].as_array().unwrap().clone();
        assert!(
            rows.iter().all(|row| row["state"] == "addressing_unknown"
                && row["ifMentioned"]["reason"] == "owner_daemon_update_required"),
            "{rows:?}"
        );
        let mut messages: Vec<_> = rows.iter().map(|row| row["eventId"].clone()).collect();
        messages.dedup();
        (
            messages.len(),
            rows.len(),
            rows.iter()
                .filter(|row| row["eventId"] == "$sealed_00")
                .count(),
        )
    };
    for reader in [&f.outsider.p, &f.owner.p] {
        assert_eq!(listed(reader).await, (16, 32, 2), "both rows of each");
    }
    sealed("sealed_16").await;
    for reader in [&f.outsider.p, &f.owner.p] {
        assert_eq!(
            listed(reader).await,
            (16, 32, 0),
            "neither row of the oldest"
        );
    }
}

/// A replaced ledger fences the Agents of its device for good. A message
/// that was waiting for one of them ends with that, as one that arrives
/// afterwards does, and its sender reads the end at once: not a wait until
/// the message's time is over. No reservation of the Agent is left that a
/// copy could reach, and its sender reads that too (`agent_retired`), not a
/// promise that it can be sent again once the Agent serves.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_replaced_ledger_ends_the_messages_its_agents_had_waiting() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let room = work::message(&f, &r, "scope").await.room_id;
    retain(&f, &r, &m, "ledger_waiting").await;
    assert_eq!(
        status_of(&f, &room, &f.outsider.p, "$ledger_waiting").await,
        json!(["pending", null, null, false])
    );
    f.domain
        .declare_executor_ledger(
            &f.owner.p,
            &f.policy,
            crate::management_agent_executor_types::ExecutorLedgerInput {
                ledger_id: "5a".repeat(32),
                fresh: true,
            },
        )
        .await
        .unwrap();
    retain(&f, &r, &m, "ledger_after").await;
    for event in ["$ledger_waiting", "$ledger_after"] {
        let row = row_of(&f, &room, &f.outsider.p, event).await;
        assert_eq!(
            json!([
                row["state"],
                row["reason"],
                row["endReason"],
                row["canSendAgain"],
                row["notOfferedBecause"]
            ]),
            json!([
                "blocked",
                "assignment_authority_changed",
                "assignment_authority_changed",
                false,
                "agent_retired"
            ]),
            "{event}"
        );
    }
}

/// A message that waits, encrypted, for a daemon that can read it is listed
/// with its thread, as an admitted one is: Matrix keeps its thread outside
/// the ciphertext. A reply names its thread's root, which the client lists
/// it under instead of the room's main line, and a read of that thread
/// lists it.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_waiting_encrypted_thread_reply_is_listed_in_its_thread() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    // The owner's computer has not said that it can read them.
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query(
        "DELETE FROM hagency_agent_v1.management_shared_executor_protocols WHERE device_id=$1",
    )
    .bind::<Text, _>(f.owner.p.device_id.as_ref().unwrap())
    .execute(&mut db)
    .await
    .unwrap();
    let sealed = async |id: &str, root: Option<&str>| {
        let mut event = work::message(&f, &r, id).await;
        event.body = String::new();
        event.mentioned_mxids = Default::default();
        event.encrypted = true;
        event.thread_root = root.map(str::to_owned);
        f.domain
            .route_shared_event(&f.policy, &event, now_ms(), &m.gateway)
            .await
            .unwrap();
        event.room_id
    };
    let room = sealed("sealed_root", None).await;
    sealed("sealed_reply", Some("$sealed_root")).await;
    sealed("sealed_aside", Some("$another_root")).await;
    // Each listed message, and the thread root its row names.
    let listed = async |reader: &Principal, thread: Option<&str>| {
        let query =
            serde_json::from_value(json!({"roomId": room, "executionThread": thread})).unwrap();
        let read = f.domain.shared_approvals(reader, query).await.unwrap();
        let mut rows: Vec<_> = read["executions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                assert_eq!(row["ifMentioned"]["reason"], "owner_daemon_update_required");
                json!([row["eventId"], row["threadRoot"]])
            })
            .collect();
        rows.sort_by_key(|row| row.to_string());
        rows
    };
    for reader in [&f.outsider.p, &f.owner.p] {
        assert_eq!(
            listed(reader, None).await,
            [
                json!(["$sealed_aside", "$another_root"]),
                json!(["$sealed_reply", "$sealed_root"]),
                json!(["$sealed_root", "$sealed_root"]),
            ]
        );
        assert_eq!(
            listed(reader, Some("$sealed_root")).await,
            [
                json!(["$sealed_reply", "$sealed_root"]),
                json!(["$sealed_root", "$sealed_root"]),
            ],
            "the root and its reply"
        );
        assert_eq!(
            listed(reader, Some("$another_root")).await,
            [json!(["$sealed_aside", "$another_root"])]
        );
    }
}

/// How a reservation is fenced for good in the test below.
#[derive(Clone, Copy, Debug)]
enum Fence {
    /// Its manager cancels its request.
    Cancelled,
    /// A rule of the database fences its intent, as the end of its pool's
    /// grants or of its time does.
    Rule,
}

const UP: &str =
    include_str!("../migrations/domain/2026-11-29-000162_end_waits_of_fenced_reservations/up.sql");
const DOWN: &str = include_str!(
    "../migrations/domain/2026-11-29-000162_end_waits_of_fenced_reservations/down.sql"
);
// Migration 000164's rule for the records of work given up, which 000162
// re-creates in its own form: put back after each run of 000162, as the
// tests after this one expect it, whichever they are (the CI runs every
// fourth test in a database of its own).
const WORK_CAUSE_UP: &str =
    include_str!("../migrations/domain/2026-11-30-000164_work_given_up_at_its_period/up.sql");
/// The state and reason a message's intake record holds.
async fn recorded(db: &mut AsyncPgConnection, assignment: &str, event: &str) -> String {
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

/// A reservation fenced for good ends at once every message still waiting
/// for it, whatever fenced it, and records that end as it does for a message
/// that arrives afterwards. The sender reads that no reservation of the
/// Agent is left that a copy could reach (`agent_retired`), never that the
/// message can be sent again once the Agent serves. Nobody else is told.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_fenced_reservation_ends_its_waiting_messages_and_retires_its_agent() {
    for fence in [Fence::Cancelled, Fence::Rule] {
        let (f, r, _admin, a, m) = Box::pin(setup()).await;
        let room = work::message(&f, &r, "scope").await.room_id;
        let (waiting, after) = (
            format!("fenced_waiting_{fence:?}"),
            format!("fenced_after_{fence:?}"),
        );
        retain(&f, &r, &m, &waiting).await;
        let waiting = format!("${waiting}");
        assert_eq!(
            status_of(&f, &room, &f.outsider.p, &waiting).await,
            json!(["pending", null, null, false])
        );
        match fence {
            Fence::Cancelled => {
                let current = f
                    .domain
                    .management_agent_request(&f.outsider.p, &f.policy, &r.id)
                    .await
                    .unwrap();
                f.domain
                    .cancel_managed_agent_request(
                        &f.outsider.p,
                        &f.policy,
                        &r.id,
                        RevokeInput {
                            command_id: "fenced_cancel".into(),
                            expected_revision: current.revision,
                        },
                    )
                    .await
                    .unwrap();
            }
            Fence::Rule => {
                // Without the migration the fence leaves the message waiting;
                // the migration ends it, and runs twice.
                let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
                db.batch_execute(DOWN).await.unwrap();
                sql_query("UPDATE hagency_agent_v1.management_agent_intents SET state='fenced' WHERE request_id=$1")
                    .bind::<Text, _>(&r.id)
                    .execute(&mut db)
                    .await
                    .unwrap();
                assert_eq!(recorded(&mut db, &a.id, &waiting).await, "pending/");
                db.batch_execute(UP).await.unwrap();
                db.batch_execute(UP).await.unwrap();
                db.batch_execute(WORK_CAUSE_UP).await.unwrap();
            }
        }
        // Recorded by the fence, not only read.
        let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
        assert_eq!(
            recorded(&mut db, &a.id, &waiting).await,
            "blocked/assignment_authority_changed",
            "{fence:?}"
        );
        retain(&f, &r, &m, &after).await;
        for event in [waiting.clone(), format!("${after}")] {
            assert_eq!(
                status_of(&f, &room, &f.outsider.p, &event).await,
                json!([
                    "blocked",
                    "assignment_authority_changed",
                    "assignment_authority_changed",
                    false
                ]),
                "{fence:?} {event}"
            );
            assert_eq!(
                offer_of(&f, &room, &f.outsider.p, &event).await,
                json!([false, "agent_retired"]),
                "{fence:?} {event}"
            );
            assert_eq!(
                offer_of(&f, &room, &f.owner.p, &event).await,
                json!([false, null]),
                "not its sender"
            );
        }
    }
}

/// The rule that ends the waiting messages of a fenced reservation never
/// stands in the way of the fence: an error in it is a warning with the ids
/// and the error's SQLSTATE and nothing else, and the fence goes ahead (the
/// status reads the message's end from the fence all the same). The record
/// of the fence warns the same way when it cannot read the end of the
/// reservation's time from its reserve command, and is written without
/// that fact. diesel-async drops warnings, so this uses a connection of its
/// own, in a transaction it rolls back.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_fence_goes_ahead_when_ending_its_waiting_messages_fails() {
    let (f, r, _admin, a, m) = Box::pin(setup()).await;
    retain(&f, &r, &m, "fence_rule_fails").await;
    // The rules of migration 000162, which an earlier test may have put back.
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(UP).await.unwrap();
    db.batch_execute(WORK_CAUSE_UP).await.unwrap();
    let (owned, mut connection) = tokio_postgres::connect(&f.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    let reader = tokio::spawn(async move {
        while let Some(message) = std::future::poll_fn(|cx| connection.poll_message(cx)).await {
            if let Ok(tokio_postgres::AsyncMessage::Notice(notice)) = message {
                let _ = sent.send(format!("{} {}", notice.severity(), notice.message()));
            }
        }
    });
    // Through a reference, so that the client's own `execute` is called and
    // not diesel's, which takes its receiver by value.
    let client = &owned;
    client
        .batch_execute(
            "BEGIN;\
             ALTER TABLE hagency_agent_v1.management_shared_intake \
              ADD CONSTRAINT refuse_ends CHECK(false) NOT VALID;\
             ALTER TABLE hagency_agent_v1.management_agent_intents DISABLE TRIGGER USER",
        )
        .await
        .unwrap();
    client
        .execute(
            "UPDATE hagency_agent_v1.management_agent_intents \
             SET payload=jsonb_set(payload::jsonb,'{expiresAtMs}','\"soon\"')::text WHERE request_id=$1",
            &[&r.id],
        )
        .await
        .unwrap();
    client
        .batch_execute("ALTER TABLE hagency_agent_v1.management_agent_intents ENABLE TRIGGER USER")
        .await
        .unwrap();
    let fenced = client
        .execute(
            "UPDATE hagency_agent_v1.management_agent_intents SET state='fenced' \
             WHERE request_id=$1 AND state<>'fenced'",
            &[&r.id],
        )
        .await
        .unwrap();
    assert!(fenced > 0, "the reservation was not fenced before");
    let row = client
        .query_one(
            "SELECT (SELECT state FROM hagency_agent_v1.management_shared_assignments WHERE id=$1) AS assignment,\
             (SELECT state FROM hagency_agent_v1.management_shared_intake WHERE assignment_id=$1 AND event_id='$fence_rule_fails') AS intake,\
             (SELECT bool_and(NOT x.facts::jsonb ? 'reserveEndedMsAgo') FROM hagency_agent_v1.management_agent_fences x \
               JOIN hagency_agent_v1.management_agent_intents i ON i.id=x.intent_id WHERE i.request_id=$2) AS without_end",
            &[&a.id, &r.id],
        )
        .await
        .unwrap();
    let seen = (
        row.get::<_, String>("assignment"),
        row.get::<_, String>("intake"),
        row.get::<_, Option<bool>>("without_end"),
    );
    client.batch_execute("ROLLBACK").await.unwrap();
    drop(owned);
    reader.await.unwrap();
    let warnings: Vec<String> = std::iter::from_fn(|| received.try_recv().ok()).collect();
    assert_eq!(seen, ("fenced".into(), "pending".into(), Some(true)));
    // 23514 is check_violation, the refusal the test put on the intake, and
    // 22P02 the reserve command's end that does not read as a number.
    assert!(
        warnings.contains(&format!(
            "WARNING fenced_assignment_waits_not_ended assignment={} request={} sqlstate=23514",
            a.id, r.id
        )),
        "{warnings:?}"
    );
    let unread = format!(" request={} sqlstate=22P02", r.id);
    assert!(
        warnings.iter().any(
            |w| w.starts_with("WARNING agent_fence_reserve_end_unread intent=")
                && w.ends_with(&unread)
        ),
        "{warnings:?}"
    );
}
/// A message is answered within 24 hours of its arrival, also once its work
/// was given to a process: work its process accepted and never began is the
/// process's until those hours are over, and then the work poll gives it up.
/// The message reads as expired, as one that waited out its hours does, and
/// its sender may send it again. A start that comes later is refused:
/// nothing of it has run or will.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn work_never_begun_is_given_up_once_its_message_is_a_day_old() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (_d, activity) = qualify(&f).await;
    retain(&f, &r, &m, "unbegun_day").await;
    let event = "$unbegun_day";
    let poll = async || {
        f.domain
            .poll_shared_work(
                &f.owner.p,
                &f.policy,
                activity.authority.clone(),
                &m.gateway,
            )
            .await
            .unwrap()
    };
    let w = poll().await.unwrap();
    let input = SharedWorkInput {
        authority: activity.authority.clone(),
        work_id: w.id.clone(),
        work_digest: allocation_digest(&w).unwrap(),
    };
    f.domain
        .acknowledge_shared_work(&f.owner.p, &f.policy, input.clone(), &m.gateway)
        .await
        .unwrap();
    let room = work::message(&f, &r, "scope").await.room_id;
    // Read at one moment; the work was made when its message arrived, which
    // is moved back to put the message's 24 hours around that moment.
    let now = db_now(&f).await;
    f.domain.set_management_test_clock(now).await.unwrap();
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    let made = async |db: &mut AsyncPgConnection, at: i64| {
        db.batch_execute(&format!(
            "ALTER TABLE hagency_agent_v1.management_shared_work DISABLE TRIGGER USER;\
             UPDATE hagency_agent_v1.management_shared_work SET created_at_ms={at} WHERE id='{id}';\
             ALTER TABLE hagency_agent_v1.management_shared_work ENABLE TRIGGER USER",
            id = w.id
        ))
        .await
        .unwrap();
    };
    made(&mut db, now - 86_400_000 + 1).await;
    assert_eq!(
        poll().await.map(|v| v.id),
        Some(w.id.clone()),
        "still its process's"
    );
    assert_eq!(
        status_of(&f, &room, &f.outsider.p, event).await,
        json!(["acknowledged", null, null, false])
    );
    made(&mut db, now - 86_400_000 - 1).await;
    let given_up = poll().await;
    let late = f
        .domain
        .start_current_work(&f.owner.p, &f.policy, input, &m.gateway)
        .await;
    let (expired, owner) = (
        status_of(&f, &room, &f.outsider.p, event).await,
        status_of(&f, &room, &f.owner.p, event).await,
    );
    f.domain.reset_management_test_clock().await.unwrap();
    assert!(given_up.is_none());
    // Refused: this work reads its thread first, which its start route
    // refuses as well.
    assert!(matches!(late, Err(crate::Error::Conflict(_))), "{late:?}");
    assert_eq!(
        expired,
        json!(["expired", "event_expired", "event_expired", true])
    );
    assert_eq!(
        owner,
        json!(["expired", "event_expired", "event_expired", false])
    );
    assert_eq!(
        sql_query("SELECT count(*)::bigint AS count FROM hagency_agent_v1.management_shared_work WHERE id=$1 AND state='cancelled' AND started_at_ms IS NULL")
            .bind::<Text, _>(&w.id)
            .get_result::<Count>(&mut db)
            .await
            .unwrap()
            .count,
        1,
        "never begun"
    );
    // The end is recorded, at that moment.
    assert_eq!(
        sql_query("SELECT count(*)::bigint AS count FROM hagency_agent_v1.management_shared_work_expiries WHERE work_id=$1 AND expired_at_ms=$2")
            .bind::<Text, _>(&w.id)
            .bind::<BigInt, _>(now)
            .get_result::<Count>(&mut db)
            .await
            .unwrap()
            .count,
        1
    );
}

/// Work whose message's day is over is given up without a work poll as well:
/// by a renewal of its process's activity lease, and by a start of it, which
/// is refused (`shared_work_not_started`) and keeps the record of the end it
/// found. Either way the end is recorded and its message reads as expired.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn work_past_its_day_is_given_up_by_a_start_or_a_renewal() {
    use crate::management_shared_context_types::{SharedContextInput, SharedContextStartInput};
    // A process takes one message, so each way has its own.
    for by_start in [false, true] {
        let (f, r, _admin, _a, m) = Box::pin(setup()).await;
        let (_d, activity) = qualify(&f).await;
        let id = if by_start {
            "past_day_start"
        } else {
            "past_day_renewal"
        };
        retain(&f, &r, &m, id).await;
        let w = f
            .domain
            .poll_shared_work(
                &f.owner.p,
                &f.policy,
                activity.authority.clone(),
                &m.gateway,
            )
            .await
            .unwrap()
            .unwrap();
        let input = SharedWorkInput {
            authority: activity.authority.clone(),
            work_id: w.id.clone(),
            work_digest: allocation_digest(&w).unwrap(),
        };
        f.domain
            .acknowledge_shared_work(&f.owner.p, &f.policy, input.clone(), &m.gateway)
            .await
            .unwrap();
        let context = if by_start {
            let context = f
                .domain
                .freeze_shared_context(
                    &f.owner.p,
                    &f.policy,
                    &w.id,
                    SharedContextInput {
                        authority: activity.authority.clone(),
                        work_digest: input.work_digest.clone(),
                        version: 3,
                    },
                    &m.gateway,
                )
                .await
                .unwrap();
            Some(context)
        } else {
            None
        };
        // Made a day and a millisecond ago.
        let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
        db.batch_execute(&format!(
            "ALTER TABLE hagency_agent_v1.management_shared_work DISABLE TRIGGER USER;\
             UPDATE hagency_agent_v1.management_shared_work SET created_at_ms=(extract(epoch from clock_timestamp())*1000)::bigint-86400001 WHERE id='{}';\
             ALTER TABLE hagency_agent_v1.management_shared_work ENABLE TRIGGER USER",
            w.id
        ))
        .await
        .unwrap();
        if let Some(context) = context {
            let late = f
                .domain
                .start_shared_context_work(
                    &f.owner.p,
                    &f.policy,
                    &w.id,
                    SharedContextStartInput {
                        authority: activity.authority.clone(),
                        work_digest: input.work_digest.clone(),
                        context_digest: context.context_digest,
                        input_digest: context.input_digest,
                    },
                    &m.gateway,
                )
                .await;
            assert!(
                matches!(late, Err(crate::Error::Conflict("shared_work_not_started"))),
                "{late:?}"
            );
        } else {
            f.domain
                .renew_shared_activity(
                    &f.owner.p,
                    &f.policy,
                    SharedActivityRenewInput {
                        authority: activity.authority.clone(),
                        renewal_id: "renewal_past_day".into(),
                    },
                    &m.gateway,
                )
                .await
                .unwrap();
        }
        assert_eq!(
            sql_query("SELECT count(*)::bigint AS count FROM hagency_agent_v1.management_shared_work_expiries e JOIN hagency_agent_v1.management_shared_work w ON w.id=e.work_id WHERE e.work_id=$1 AND e.cause='day' AND w.state='cancelled' AND w.started_at_ms IS NULL")
                .bind::<Text, _>(&w.id)
                .get_result::<Count>(&mut db)
                .await
                .unwrap()
                .count,
            1,
            "recorded (by a start: {by_start})"
        );
        let room = work::message(&f, &r, "scope").await.room_id;
        assert_eq!(
            status_of(&f, &room, &f.outsider.p, &format!("${id}")).await,
            json!(["expired", "event_expired", "event_expired", true])
        );
    }
}

/// The row of an encrypted message that waits for a daemon able to read it,
/// and was never admitted. Whether the message is about the row's Agent is in
/// its ciphertext, which the server does not read, so a message that
/// mentions the Agent and one that does not have the same row: it offers
/// nothing itself, says what it would say if the message is about its Agent
/// (`ifMentioned`, `canSendAgainIfMentioned`), and how to tell (`addressing`:
/// a message of anyone but the manager of a pool Agent in its own room is
/// about the Agent only if it mentions it). Such a message waits, here for
/// the owner's daemon, within its 24 hours, and has ended once they are over
/// (admission then gives it that end): it then reads as expired while its
/// record is kept, and could be sent again by the rule of every other
/// message, here also only once its Agent's computer can read an encrypted
/// message. The daemon that reads it then admits it ended, and its row is an
/// ordinary one. One whose reservation is fenced for good ends at once. A
/// record past its keeping is removed.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn an_encrypted_message_that_waited_out_its_day_reads_as_expired() {
    use crate::identity::CLAIM_WINDOW_MS;
    let (f, r, _admin, a, m) = Box::pin(setup()).await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    let daemon = async |db: &mut AsyncPgConnection, until: i64| {
        sql_query("UPDATE hagency_agent_v1.management_shared_executor_protocols SET observed_at_ms=least(observed_at_ms,$2),expires_at_ms=$2 WHERE device_id=$1")
            .bind::<Text, _>(f.owner.p.device_id.as_ref().unwrap())
            .bind::<BigInt, _>(until)
            .execute(db)
            .await
            .unwrap();
    };
    // The owner's computer is away.
    daemon(&mut db, 1).await;
    // A message that mentions the Agent (`named`) or not. The server is
    // given the mention here, as it never is for ciphertext; it reads none.
    let sealed = async |id: &str, named: bool| {
        let mut event = work::message(&f, &r, id).await;
        event.body = String::new();
        if !named {
            event.mentioned_mxids = Default::default();
        }
        event.encrypted = true;
        f.domain
            .route_shared_event(&f.policy, &event, now_ms(), &m.gateway)
            .await
            .unwrap();
        event.room_id
    };
    let room = sealed("sealed_day", false).await;
    sealed("sealed_named", true).await;
    // One the daemon reads once its day is over.
    sealed("sealed_late", true).await;
    encrypted_room(&m, &room);
    // What `reader` reads of a message: of both messages, the same.
    let read = async |reader: &Principal, event: &str| {
        let row = row_of(&f, &room, reader, event).await;
        // What the answer is worked out from stays on the server, and the
        // row says nothing of the message as itself.
        for kept in [
            "fromViewer",
            "agentAvailable",
            "agentRuns",
            "copyCanRun",
            "allowanceSpent",
            "agentRetired",
            "noPeriod",
            "reason",
            "endReason",
            "notOfferedBecause",
        ] {
            assert!(row.get(kept).is_none(), "{kept}: {row}");
        }
        assert_eq!(row["agentId"], a.agent_id.as_str());
        assert!(row["agentMxid"].is_string());
        json!([
            row["addressing"],
            row["state"],
            row["canSendAgain"],
            row["canSendAgainIfMentioned"],
            row["ifMentioned"]
        ])
    };
    let status = async |reader: &Principal| {
        let day = read(reader, "$sealed_day").await;
        assert_eq!(
            read(reader, "$sealed_named").await,
            day,
            "a mention is not read"
        );
        day
    };
    let row = |again: bool, mentioned: Value| {
        json!(["mention", "addressing_unknown", false, again, mentioned])
    };
    assert_eq!(
        status(&f.outsider.p).await,
        row(
            false,
            json!({"state": "blocked", "reason": "owner_daemon_unavailable"})
        )
    );
    // They arrived a day and a claim window ago, less a millisecond.
    let aged = async |db: &mut AsyncPgConnection, events: &[&str], ago: i64| {
        for event in events {
            sql_query("UPDATE hagency_agent_v1.management_shared_e2ee_candidates SET received_at_ms=$2 WHERE event_id=$1")
                .bind::<Text, _>(*event)
                .bind::<BigInt, _>(db_now(&f).await - ago)
                .execute(&mut *db)
                .await
                .unwrap();
        }
    };
    let both = ["$sealed_day", "$sealed_named"];
    let three = ["$sealed_day", "$sealed_named", "$sealed_late"];
    aged(&mut db, &three, 86_400_000 + CLAIM_WINDOW_MS - 1_000).await;
    assert_eq!(
        status(&f.outsider.p).await,
        row(
            false,
            json!({"state": "blocked", "reason": "owner_daemon_unavailable"})
        ),
        "it still waits a claim window past its day"
    );
    aged(&mut db, &three, 86_400_000 + CLAIM_WINDOW_MS + 1_000).await;
    let ended =
        json!({"state": "expired", "reason": "event_expired", "endReason": "event_expired"});
    let mut unavailable = ended.clone();
    // Its Agent runs, but a copy would wait for the same computer.
    unavailable["notOfferedBecause"] = json!("agent_unavailable");
    assert_eq!(status(&f.outsider.p).await, row(false, unavailable));
    daemon(&mut db, db_now(&f).await + 3_600_000).await;
    assert_eq!(status(&f.outsider.p).await, row(true, ended.clone()));
    assert_eq!(
        status(&f.owner.p).await,
        row(false, ended.clone()),
        "never to the owner"
    );
    // The daemon is given one to read while its record is kept, and admits
    // one about its Agent ended: its row is then an ordinary one.
    let handed = handed_out(&f.domain.shared_crypto_poll(&f.owner.p, None).await.unwrap());
    assert!(
        handed.iter().all(|event| three.contains(&event.as_str())),
        "{handed:?}"
    );
    assert_eq!(handed.len(), 3);
    assert_eq!(
        confirm(&f, &m, &a.id, "$sealed_late", true).await,
        json!({"confirmed": true})
    );
    assert_eq!(
        admitted(&f, &room, &f.outsider.p, "$sealed_late", &a.agent_id).await,
        json!(["expired", "event_expired", "event_expired", true, null])
    );
    // Its Agent runs, a process of it has qualified, and the daemon has
    // read it, yet nothing offers it to run; a message read within its day
    // is offered.
    f.domain
        .observe_shared_daemon_protocol(&f.owner.p, true)
        .await
        .unwrap();
    qualify(&f).await;
    let offered = async || {
        f.domain
            .poll_shared_demand(&f.owner.p, &f.policy, SharedDemandPollInput::default())
            .await
            .unwrap()
            .demand
            .map(|demand| demand.offer.event_id)
    };
    assert_eq!(offered().await, None);
    sealed("sealed_fresh", true).await;
    confirm(&f, &m, &a.id, "$sealed_fresh", true).await;
    assert_eq!(offered().await.as_deref(), Some("$sealed_fresh"));
    assert_eq!(status(&f.outsider.p).await, row(true, ended.clone()));
    // Its record is kept when the next one arrives, a day after it,
    aged(&mut db, &both, 7 * 86_400_000 - 60_000).await;
    sealed("sealed_kept", false).await;
    assert_eq!(status(&f.outsider.p).await, row(true, ended.clone()));
    // and removed when one arrives after its keeping.
    aged(&mut db, &both, 7 * 86_400_000).await;
    daemon(&mut db, 1).await;
    sealed("sealed_next", false).await;
    let query = serde_json::from_value(json!({"roomId": room})).unwrap();
    let listed = f
        .domain
        .shared_approvals(&f.outsider.p, query)
        .await
        .unwrap();
    assert!(
        listed["executions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| !both.contains(&row["eventId"].as_str().unwrap())),
        "{listed}"
    );
    // A reservation fenced for good ends the one that waits at once.
    sql_query(
        "UPDATE hagency_agent_v1.management_agent_intents SET state='fenced' WHERE request_id=$1",
    )
    .bind::<Text, _>(&r.id)
    .execute(&mut db)
    .await
    .unwrap();
    assert_eq!(
        read(&f.outsider.p, "$sealed_next").await,
        row(
            false,
            json!({
                "state": "blocked",
                "reason": "assignment_authority_changed",
                "endReason": "assignment_authority_changed",
                "notOfferedBecause": "agent_retired"
            })
        )
    );
}

/// An encrypted message that its owner's daemon, able to read it, has not
/// confirmed yet is listed as waiting: as one that waits for the Agent if it
/// is about the Agent, and as nothing else. A stop of its Agent ends it, as
/// it ends a message in the clear that waits: it can no longer run, and its
/// sender reads that the Agent is stopped. Once the daemon has found it is
/// not about the Agent, it is no longer listed. Its sender, and the Agent's
/// owner, read it.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn an_encrypted_message_not_yet_confirmed_is_listed_as_waiting() {
    let (f, r, _admin, a, m) = Box::pin(setup()).await;
    f.domain
        .observe_shared_daemon_protocol(&f.owner.p, true)
        .await
        .unwrap();
    let mut event = work::message(&f, &r, "sealed_waiting").await;
    event.body = String::new();
    event.mentioned_mxids = Default::default();
    event.encrypted = true;
    f.domain
        .route_shared_event(&f.policy, &event, now_ms(), &m.gateway)
        .await
        .unwrap();
    let room = event.room_id.clone();
    let waiting = json!(["mention", "addressing_unknown", false, false, {"state": "pending", "reason": null}]);
    let read = async |reader: &Principal| {
        let row = row_of(&f, &room, reader, "$sealed_waiting").await;
        json!([
            row["addressing"],
            row["state"],
            row["canSendAgain"],
            row["canSendAgainIfMentioned"],
            row["ifMentioned"]
        ])
    };
    for reader in [&f.outsider.p, &f.owner.p] {
        assert_eq!(read(reader).await, waiting);
    }
    let query = serde_json::from_value(json!({"roomId": room})).unwrap();
    assert_eq!(
        f.domain.shared_approvals(&f.admin.p, query).await.unwrap()["executions"],
        json!([]),
        "nobody else"
    );
    // Its Agent is stopped.
    f.domain
        .change_shared_run_control(
            &f.outsider.p,
            &f.policy,
            &a.id,
            intake_tests::change("stop_waiting", 2, "paused"),
            &m.gateway,
        )
        .await
        .unwrap();
    assert_eq!(
        read(&f.outsider.p).await,
        json!(["mention", "addressing_unknown", false, false, {
            "state": "cancelled",
            "reason": "explicit_stop",
            "endReason": "explicit_stop",
            "notOfferedBecause": "agent_stopped"
        }]),
        "ended by the stop"
    );
    // The daemon found that it is not about the Agent.
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("UPDATE hagency_agent_v1.management_shared_e2ee_candidates SET state='ignored' WHERE event_id='$sealed_waiting'")
        .execute(&mut db)
        .await
        .unwrap();
    let query = serde_json::from_value(json!({"roomId": room})).unwrap();
    assert_eq!(
        f.domain
            .shared_approvals(&f.outsider.p, query)
            .await
            .unwrap()["executions"],
        json!([])
    );
}

/// Has the Matrix facts that a confirmation reads say that `room` is
/// encrypted.
fn encrypted_room(m: &MatrixFixture, room: &str) {
    m.states.lock().unwrap().get_mut(room).unwrap().push(
        json!({"type":"m.room.encryption","state_key":"","content":{"algorithm":"m.megolm.v1.aes-sha2"}}),
    );
}

/// Routes `id`, a message in the clear to `r`'s Agent, as such a message is
/// routed before its room is encrypted: in an encrypted room one ends at
/// once (`room_authority_changed`). Its room is encrypted again after it.
async fn in_the_clear(f: &Fixture, r: &ManagedAgentRequest, m: &MatrixFixture, id: &str) {
    let event = work::message(f, r, id).await;
    let encryption = {
        let mut states = m.states.lock().unwrap();
        let state = states.get_mut(&event.room_id).unwrap();
        let at = state.iter().position(|e| e["type"] == "m.room.encryption");
        at.map(|at| state.remove(at))
    };
    f.domain
        .route_shared_event(&f.policy, &event, received(f).await, &m.gateway)
        .await
        .unwrap();
    if let Some(encryption) = encryption {
        m.states
            .lock()
            .unwrap()
            .get_mut(&event.room_id)
            .unwrap()
            .push(encryption);
    }
}

/// Routes `id`, an encrypted message of `r`'s room that mentions no one the
/// server can read, as ingress does: stamped by this host's clock, here past
/// the moment the latest run of the Agent of assignment `a` began, which the
/// database's clock stamped.
async fn sealed(f: &Fixture, r: &ManagedAgentRequest, m: &MatrixFixture, a: &str, id: &str) {
    let control = f.domain.shared_run_control(&f.outsider.p, a).await.unwrap();
    while control
        .running_since_ms
        .is_some_and(|since| crate::api::now_ms() <= since)
    {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    let mut event = work::message(f, r, id).await;
    event.body = String::new();
    event.mentioned_mxids = Default::default();
    event.encrypted = true;
    f.domain
        .route_shared_event(&f.policy, &event, crate::api::now_ms(), &m.gateway)
        .await
        .unwrap();
}

/// The owner's daemon says whether `event` is about the Agent of assignment
/// `a` (and mentions it).
async fn confirm(f: &Fixture, m: &MatrixFixture, a: &str, event: &str, about: bool) -> Value {
    f.domain
        .shared_crypto_confirm(
            &f.owner.p,
            serde_json::from_value(json!({"assignmentId": a, "eventId": event, "addressed": about, "mentioned": about})).unwrap(),
            &m.gateway,
        )
        .await
        .unwrap()
}

/// The events a crypto poll hands out to be read.
fn handed_out(poll: &Value) -> Vec<String> {
    poll["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|scope| scope["events"].as_array().unwrap().clone())
        .map(|event| event["event_id"].as_str().unwrap().to_owned())
        .collect()
}

/// The row that `reader` reads of `event` for the Agent `agent`.
async fn agent_row(f: &Fixture, room: &str, reader: &Principal, event: &str, agent: &str) -> Value {
    let query = serde_json::from_value(json!({"roomId": room})).unwrap();
    let read = f.domain.shared_approvals(reader, query).await.unwrap();
    read["executions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["eventId"] == event && row["agentId"] == agent)
        .cloned()
        .unwrap_or_else(|| panic!("{event} for {agent}: {read}"))
}

/// What `reader` reads of an encrypted message never admitted, for the
/// Agent `agent`: whether it would be offered, and what it would say, if it
/// is about the Agent. The row itself offers nothing.
async fn if_mentioned(
    f: &Fixture,
    room: &str,
    reader: &Principal,
    event: &str,
    agent: &str,
) -> Value {
    let row = agent_row(f, room, reader, event, agent).await;
    assert_eq!(
        json!([row["state"], row["canSendAgain"]]),
        json!(["addressing_unknown", false]),
        "{row}"
    );
    json!([row["canSendAgainIfMentioned"], row["ifMentioned"]])
}

/// What `reader` reads of an admitted message for the Agent `agent`: its
/// state, reason and end, whether it is offered, and why not.
async fn admitted(f: &Fixture, room: &str, reader: &Principal, event: &str, agent: &str) -> Value {
    let row = agent_row(f, room, reader, event, agent).await;
    assert!(row.get("addressing").is_none(), "{row}");
    json!([
        row["state"],
        row["reason"],
        row["endReason"],
        row["canSendAgain"],
        row.get("notOfferedBecause")
    ])
}

/// An encrypted message whose Agent does not run when it arrives, or is
/// stopped before its owner's daemon has read it, ends as a message in the
/// clear ends at the same step, and reads so before the daemon has read it:
/// one that arrived while its Agent was stopped as `paused`
/// (`paused_at_receipt`), and one whose Agent was stopped after it arrived
/// as `cancelled` (`explicit_stop`), also once the Agent runs again. Its
/// sender reads that the Agent is stopped, and is offered to send it again
/// once it runs. The daemon is given it to read only while the Agent runs,
/// and admits it with that end: nothing runs it.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn an_encrypted_message_to_a_stopped_agent_ends_as_one_in_the_clear() {
    let (f, r, _admin, a, m) = Box::pin(setup()).await;
    f.domain
        .observe_shared_daemon_protocol(&f.owner.p, true)
        .await
        .unwrap();
    let room = work::message(&f, &r, "scope").await.room_id;
    encrypted_room(&m, &room);
    let agent = a.agent_id.as_str();
    let control = async |command: &str, revision: i64, mode: &str| {
        f.domain
            .change_shared_run_control(
                &f.outsider.p,
                &f.policy,
                &a.id,
                intake_tests::change(command, revision, mode),
                &m.gateway,
            )
            .await
            .unwrap();
    };
    // Each encrypted message has a message in the clear beside it that
    // arrives at the same step, and reads as it does.
    let plain = async |id: &str| in_the_clear(&f, &r, &m, id).await;
    let as_plain = |end: &Value, offered: bool, why: Option<&str>| {
        json!([end["state"], end["reason"], end["endReason"], offered, why])
    };
    // It arrives while its Agent runs, and waits; then the Agent is stopped.
    sealed(&f, &r, &m, &a.id, "stopped_after").await;
    plain("plain_after").await;
    assert_eq!(
        if_mentioned(&f, &room, &f.outsider.p, "$stopped_after", agent).await,
        json!([false, {"state": "pending", "reason": null}])
    );
    assert_eq!(
        agent_row(&f, &room, &f.outsider.p, "$plain_after", agent).await["state"],
        "pending"
    );
    control("stop_sealed", 2, "paused").await;
    // It arrives while its Agent is stopped.
    sealed(&f, &r, &m, &a.id, "arrived_stopped").await;
    plain("plain_stopped").await;
    let ends = [
        (
            "$stopped_after",
            "$plain_after",
            json!({"state": "cancelled", "reason": "explicit_stop", "endReason": "explicit_stop"}),
        ),
        (
            "$arrived_stopped",
            "$plain_stopped",
            json!({"state": "paused", "reason": "paused_at_receipt", "endReason": "paused_at_receipt"}),
        ),
    ];
    for (event, clear, end) in &ends {
        let mut told = end.clone();
        told["notOfferedBecause"] = json!("agent_stopped");
        assert_eq!(
            if_mentioned(&f, &room, &f.outsider.p, event, agent).await,
            json!([false, told]),
            "{event}"
        );
        assert_eq!(
            if_mentioned(&f, &room, &f.owner.p, event, agent).await,
            json!([false, end]),
            "{event}: only its sender is told why"
        );
        assert_eq!(
            admitted(&f, &room, &f.outsider.p, clear, agent).await,
            as_plain(end, false, Some("agent_stopped")),
            "{clear}"
        );
        assert_eq!(
            admitted(&f, &room, &f.owner.p, clear, agent).await,
            as_plain(end, false, None),
            "{clear}"
        );
    }
    // The daemon is given neither while its Agent is stopped.
    assert_eq!(
        f.domain.shared_crypto_poll(&f.owner.p, None).await.unwrap()["scopes"],
        json!([])
    );
    control("run_sealed", 3, "running").await;
    for (event, clear, end) in &ends {
        assert_eq!(
            if_mentioned(&f, &room, &f.outsider.p, event, agent).await,
            json!([true, end]),
            "{event}: offered once its Agent runs"
        );
        assert_eq!(
            if_mentioned(&f, &room, &f.owner.p, event, agent).await,
            json!([false, end]),
            "{event}: never to the owner"
        );
        assert_eq!(
            admitted(&f, &room, &f.outsider.p, clear, agent).await,
            as_plain(end, true, None),
            "{clear}"
        );
    }
    // Now the daemon is given both to read, and admits each with its end.
    let handed = handed_out(&f.domain.shared_crypto_poll(&f.owner.p, None).await.unwrap());
    for (event, _, end) in &ends {
        assert!(handed.contains(&(*event).to_owned()), "{handed:?}");
        assert_eq!(
            confirm(&f, &m, &a.id, event, true).await,
            json!({"confirmed": true})
        );
        assert_eq!(
            admitted(&f, &room, &f.outsider.p, event, agent).await,
            json!([end["state"], end["reason"], end["endReason"], true, null]),
            "{event}"
        );
    }
    let items = f
        .domain
        .shared_intake_history(
            &f.outsider.p,
            &a.id,
            crate::management_shared_intake_types::SharedIntakeQuery { after: None },
        )
        .await
        .unwrap()
        .items;
    let mut recorded: Vec<_> = items
        .iter()
        .map(|i| json!([i.event_id, i.state, i.reason]))
        .collect();
    recorded.sort_by_key(|row| row.to_string());
    assert_eq!(
        recorded,
        [
            json!(["$arrived_stopped", "paused", "paused_at_receipt"]),
            json!(["$plain_after", "cancelled", "explicit_stop"]),
            json!(["$plain_stopped", "paused", "paused_at_receipt"]),
            json!(["$stopped_after", "cancelled", "explicit_stop"])
        ]
    );
    // Nothing is offered to run, though a process of the Agent has
    // qualified.
    qualify(&f).await;
    assert!(
        f.domain
            .poll_shared_demand(&f.owner.p, &f.policy, SharedDemandPollInput::default())
            .await
            .unwrap()
            .demand
            .is_none()
    );
}

/// An encrypted message to an Agent that waits to be started ends when it
/// arrives, as one in the clear does (`manual_start_required`): its sender
/// reads that the Agent is stopped, and is offered to send it again once
/// the Agent's manager has started it. The message itself never runs: the
/// daemon admits it with that end. An Agent of the room that runs waits for
/// the same message.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn an_encrypted_message_to_an_agent_never_started_ends_when_it_arrives() {
    let (mut f, r, admin, a, m) = Box::pin(setup()).await;
    // An Agent placed while messages were not kept for it waits to be
    // started (`manual`); no later change makes one so.
    f.policy = f.policy.with_shared_durable_intake(false);
    let (asked, second) = Box::pin(work::another_assignment(&f, &r, &admin, &m, 2)).await;
    f.policy = f.policy.with_shared_durable_intake(true);
    assert_eq!(
        f.domain
            .shared_run_control(&f.outsider.p, &second.id)
            .await
            .unwrap()
            .mode,
        "manual"
    );
    f.domain
        .observe_shared_daemon_protocol(&f.owner.p, true)
        .await
        .unwrap();
    let room = work::message(&f, &r, "scope").await.room_id;
    encrypted_room(&m, &room);
    sealed(&f, &r, &m, &a.id, "to_manual").await;
    // A message in the clear to that Agent, for comparison.
    assert_eq!(
        work::message(&f, &asked, "to_manual_plain").await.room_id,
        room
    );
    in_the_clear(&f, &asked, &m, "to_manual_plain").await;
    let end = json!({"state": "paused", "reason": "manual_start_required", "endReason": "manual_start_required"});
    let mut told = end.clone();
    told["notOfferedBecause"] = json!("agent_stopped");
    assert_eq!(
        if_mentioned(&f, &room, &f.outsider.p, "$to_manual", &second.agent_id).await,
        json!([false, told])
    );
    assert_eq!(
        admitted(
            &f,
            &room,
            &f.outsider.p,
            "$to_manual_plain",
            &second.agent_id
        )
        .await,
        json!([
            end["state"],
            end["reason"],
            end["endReason"],
            false,
            "agent_stopped"
        ]),
        "as one in the clear"
    );
    assert_eq!(
        if_mentioned(&f, &room, &f.outsider.p, "$to_manual", &a.agent_id).await,
        json!([false, {"state": "pending", "reason": null}]),
        "the Agent that runs"
    );
    f.domain
        .change_shared_run_control(
            &f.outsider.p,
            &f.policy,
            &second.id,
            intake_tests::change("start_second", 1, "running"),
            &m.gateway,
        )
        .await
        .unwrap();
    // Once its manager has started it, the sender is offered to send each
    // again; neither message itself is started.
    assert_eq!(
        if_mentioned(&f, &room, &f.outsider.p, "$to_manual", &second.agent_id).await,
        json!([true, end])
    );
    assert_eq!(
        confirm(&f, &m, &second.id, "$to_manual", true).await,
        json!({"confirmed": true})
    );
    for event in ["$to_manual", "$to_manual_plain"] {
        assert_eq!(
            admitted(&f, &room, &f.outsider.p, event, &second.agent_id).await,
            json!([
                "paused",
                "manual_start_required",
                "manual_start_required",
                true,
                null
            ]),
            "{event}"
        );
    }
    // Neither waits: both lanes take only a message that does (a demand
    // poll `pending` ones, the budget lane those that wait or are blocked).
    let items = f
        .domain
        .shared_intake_history(
            &f.outsider.p,
            &second.id,
            crate::management_shared_intake_types::SharedIntakeQuery { after: None },
        )
        .await
        .unwrap()
        .items;
    let mut recorded: Vec<_> = items
        .iter()
        .map(|i| json!([i.event_id, i.state, i.reason]))
        .collect();
    recorded.sort_by_key(|row| row.to_string());
    assert_eq!(
        recorded,
        [
            json!(["$to_manual", "paused", "manual_start_required"]),
            json!(["$to_manual_plain", "paused", "manual_start_required"])
        ]
    );
}

/// Only a stop, and a run after it, change an Agent's run control: its
/// manager's Run while it runs leaves the revision as it is, and a message in
/// the clear and an encrypted one that wait for the Agent read alike across
/// it, and both still wait.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_run_while_running_leaves_both_kinds_of_message_waiting() {
    let (f, r, _admin, a, m) = Box::pin(setup()).await;
    f.domain
        .observe_shared_daemon_protocol(&f.owner.p, true)
        .await
        .unwrap();
    let room = work::message(&f, &r, "scope").await.room_id;
    encrypted_room(&m, &room);
    let agent = a.agent_id.as_str();
    sealed(&f, &r, &m, &a.id, "sealed_waits").await;
    in_the_clear(&f, &r, &m, "clear_waits").await;
    let both = async || {
        let row = agent_row(&f, &room, &f.outsider.p, "$clear_waits", agent).await;
        (
            json!([row["state"], row.get("reason"), row["canSendAgain"]]),
            if_mentioned(&f, &room, &f.outsider.p, "$sealed_waits", agent).await,
        )
    };
    let waiting = (
        json!(["pending", null, false]),
        json!([false, {"state": "pending", "reason": null}]),
    );
    assert_eq!(both().await, waiting);
    let before = f
        .domain
        .shared_run_control(&f.outsider.p, &a.id)
        .await
        .unwrap()
        .revision;
    let applied = f
        .domain
        .change_shared_run_control(
            &f.outsider.p,
            &f.policy,
            &a.id,
            intake_tests::change("run_again", before, "running"),
            &m.gateway,
        )
        .await
        .unwrap();
    assert_eq!(applied.applied_revision, before);
    assert_eq!(both().await, waiting);
    let handed = handed_out(&f.domain.shared_crypto_poll(&f.owner.p, None).await.unwrap());
    assert_eq!(handed, ["$sealed_waits"]);
    confirm(&f, &m, &a.id, "$sealed_waits", true).await;
    assert_eq!(
        agent_row(&f, &room, &f.outsider.p, "$sealed_waits", agent).await["state"],
        "pending"
    );
}

/// The server cannot read whether an encrypted message is about an Agent,
/// so messages about none take places among the 16 that the status lists,
/// and push an earlier one about the Agent out of the room's read. A read of
/// that message's own thread still lists it. Once the owner's daemon has
/// read them, also past their 24 hours, those about no Agent are set aside
/// and the one about it is admitted ended: the room's read lists it again,
/// and offers it to its sender.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn encrypted_messages_about_no_agent_give_their_places_up_once_read() {
    use crate::identity::CLAIM_WINDOW_MS;
    let (f, r, _admin, a, m) = Box::pin(setup()).await;
    f.domain
        .observe_shared_daemon_protocol(&f.owner.p, true)
        .await
        .unwrap();
    let room = work::message(&f, &r, "scope").await.room_id;
    encrypted_room(&m, &room);
    sealed(&f, &r, &m, &a.id, "for_agent").await;
    for n in 0..16 {
        sealed(&f, &r, &m, &a.id, &format!("chat_{n:02}")).await;
    }
    // A day and a claim window ago, in the same order.
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("UPDATE hagency_agent_v1.management_shared_e2ee_candidates SET received_at_ms=received_at_ms-$2 WHERE assignment_id=$1")
        .bind::<Text, _>(&a.id)
        .bind::<BigInt, _>(86_400_000 + CLAIM_WINDOW_MS + 1_000)
        .execute(&mut db)
        .await
        .unwrap();
    let listed = async |thread: Option<&str>| {
        let query =
            serde_json::from_value(json!({"roomId": room, "executionThread": thread})).unwrap();
        let read = f
            .domain
            .shared_approvals(&f.outsider.p, query)
            .await
            .unwrap();
        read["executions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["eventId"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let before = listed(None).await;
    assert_eq!(before.len(), 16);
    assert!(!before.contains(&"$for_agent".to_owned()), "{before:?}");
    assert_eq!(listed(Some("$for_agent")).await, ["$for_agent"]);
    // The daemon reads them all, a page at a time.
    let mut read = 0;
    loop {
        let handed = handed_out(&f.domain.shared_crypto_poll(&f.owner.p, None).await.unwrap());
        if handed.is_empty() {
            break;
        }
        for event in handed {
            confirm(&f, &m, &a.id, &event, event == "$for_agent").await;
            read += 1;
        }
    }
    assert_eq!(read, 17);
    assert_eq!(listed(None).await, ["$for_agent"]);
    assert_eq!(
        admitted(&f, &room, &f.outsider.p, "$for_agent", &a.agent_id).await,
        json!(["expired", "event_expired", "event_expired", true, null])
    );
}

/// A message's sender records, once their client has sent it again to an
/// Agent, that it did: the status offers it to that Agent no more and says
/// so (`sentAgain`), in the clear and encrypted alike, to its sender only.
/// Recording it again, also with another copy, changes nothing, and nobody
/// but its sender records it. An older server has no such route (404).
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_message_its_sender_sent_again_is_offered_no_more() {
    let (f, r, _admin, a, m) = Box::pin(setup()).await;
    f.domain
        .observe_shared_daemon_protocol(&f.owner.p, true)
        .await
        .unwrap();
    let room = work::message(&f, &r, "scope").await.room_id;
    let agent = a.agent_id.as_str();
    let mxid = read_matrix(&f, &r).await.puppet_mxid;
    in_the_clear(&f, &r, &m, "plain_sent").await;
    encrypted_room(&m, &room);
    sealed(&f, &r, &m, &a.id, "sealed_sent").await;
    // Both end by a stop, and are offered to their sender once the Agent
    // runs again.
    for (command, revision, mode) in [("stop_sent", 2, "paused"), ("run_sent", 3, "running")] {
        f.domain
            .change_shared_run_control(
                &f.outsider.p,
                &f.policy,
                &a.id,
                intake_tests::change(command, revision, mode),
                &m.gateway,
            )
            .await
            .unwrap();
    }
    let end =
        json!({"state": "cancelled", "reason": "explicit_stop", "endReason": "explicit_stop"});
    assert_eq!(
        admitted(&f, &room, &f.outsider.p, "$plain_sent", agent).await,
        json!([end["state"], end["reason"], end["endReason"], true, null])
    );
    assert_eq!(
        if_mentioned(&f, &room, &f.outsider.p, "$sealed_sent", agent).await,
        json!([true, end])
    );
    let service = svc(&f, m.gateway.clone());
    let record = async |token: &str, body: Value, status: StatusCode| {
        post(
            &service,
            "shared-execution/approvals/sent-again",
            token,
            body,
            status,
        )
        .await
    };
    let sent = |event: &str, copy: &str| json!({"roomId": room, "eventId": event, "copyEventId": copy, "agents": [mxid, "@nobody:example.test"]});
    // Nobody but its sender records it.
    assert_eq!(
        record(
            &f.owner.token,
            sent("$plain_sent", "$copy_one"),
            StatusCode::OK
        )
        .await["recorded"],
        json!([])
    );
    assert_eq!(
        admitted(&f, &room, &f.outsider.p, "$plain_sent", agent).await[3],
        true
    );
    // Its sender does, for the Agent the message was kept for.
    for copy in ["$copy_one", "$copy_one", "$copy_two"] {
        assert_eq!(
            record(&f.outsider.token, sent("$plain_sent", copy), StatusCode::OK).await["recorded"],
            json!([mxid]),
            "{copy}"
        );
    }
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    assert_eq!(
        sql_query("SELECT count(*)::bigint AS count FROM hagency_agent_v1.management_shared_sent_again WHERE event_id='$plain_sent' AND copy_event_id='$copy_one'")
            .get_result::<Count>(&mut db)
            .await
            .unwrap()
            .count,
        1,
        "one record, with the first copy"
    );
    let row = agent_row(&f, &room, &f.outsider.p, "$plain_sent", agent).await;
    assert_eq!(row["sentAgain"], true);
    assert!(row.get("notOfferedBecause").is_none(), "{row}");
    assert_eq!(
        admitted(&f, &room, &f.outsider.p, "$plain_sent", agent).await,
        json!([end["state"], end["reason"], end["endReason"], false, null])
    );
    let owner = agent_row(&f, &room, &f.owner.p, "$plain_sent", agent).await;
    assert!(
        owner.get("sentAgain").is_none(),
        "only its sender is told: {owner}"
    );
    // The encrypted one alike.
    assert_eq!(
        record(
            &f.outsider.token,
            sent("$sealed_sent", "$copy_sealed"),
            StatusCode::OK
        )
        .await["recorded"],
        json!([mxid])
    );
    assert_eq!(
        if_mentioned(&f, &room, &f.outsider.p, "$sealed_sent", agent).await,
        json!([false, end])
    );
    assert_eq!(
        agent_row(&f, &room, &f.outsider.p, "$sealed_sent", agent).await["sentAgain"],
        true
    );
    // What it cannot be is refused.
    for body in [
        json!({"roomId": "room", "eventId": "$plain_sent", "copyEventId": "$copy", "agents": [mxid]}),
        json!({"roomId": room, "eventId": "$plain_sent", "copyEventId": "$plain_sent", "agents": [mxid]}),
        json!({"roomId": room, "eventId": "plain_sent", "copyEventId": "$copy", "agents": [mxid]}),
        json!({"roomId": room, "eventId": "$plain_sent", "copyEventId": "$copy", "agents": []}),
        json!({"roomId": room, "eventId": "$plain_sent", "copyEventId": "$copy", "agents": ["agent"]}),
        json!({"roomId": room, "eventId": "$plain_sent", "copyEventId": "$copy", "agents": [mxid], "thread": "$x"}),
    ] {
        record(&f.outsider.token, body, StatusCode::BAD_REQUEST).await;
    }
    // A server without the route answers as it does for any route it does
    // not have.
    assert_eq!(
        post(
            &service,
            "shared-execution/approvals/sent-again-elsewhere",
            &f.outsider.token,
            sent("$plain_sent", "$copy_three"),
            StatusCode::NOT_FOUND,
        )
        .await["code"],
        "not_found"
    );
}

/// The pool's grant for the period after `old`'s, as its owner renews it, and
/// the database's clock moved into that period, where it stays. Returns
/// that moment.
async fn next_period(
    f: &Fixture,
    pool: &crate::management_types::Admission,
    old: &crate::management_allocation_types::ResourceGrantView,
) -> i64 {
    use crate::management_allocation_types::{GrantSuccession, SucceedGrantInput};
    let at = old.receipt.period_end_ms + 60_000;
    // The fixture's sign-ins were made to last on the real clock; they last
    // past the moved one.
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(
        "UPDATE hagency_agent_v1.sessions SET valid_until_ms=valid_until_ms+3*86400000",
    )
    .await
    .unwrap();
    f.domain.set_management_test_clock(at).await.unwrap();
    let period = old
        .receipt
        .calendar
        .as_ref()
        .unwrap()
        .period_at(at as u64)
        .unwrap();
    let mut receipt = old.receipt.clone();
    receipt.grant_id = format!("mgs_{}", &crate::secret_token()[..32]);
    receipt.grant_revision += 1;
    receipt.ledger_revision += 1;
    receipt.period_key = period.key;
    receipt.period_start_ms = period.start_ms as i64;
    receipt.period_end_ms = period.end_ms as i64;
    receipt.delegation_expires_at_ms = period.end_ms as i64;
    receipt.succession = Some(GrantSuccession {
        kind: "renewal".into(),
        predecessor_grant_id: old.id.clone(),
        predecessor_receipt_digest: old.receipt_digest.clone(),
        carried_children: 0,
        carried_retained_tokens: 0,
    });
    f.domain
        .publish_management_grant_successor(
            &f.owner.p,
            &f.policy,
            &old.id,
            SucceedGrantInput {
                command_id: "next_period_grant".into(),
                expected_contribution_revision: pool.contribution.revision,
                expected_predecessor_revision: old.revision,
                receipt,
            },
        )
        .await
        .unwrap();
    at
}

/// A pool Agent is stopped for good and reserved again by its pool's
/// resource owner (`reallocate_pool_agent`), as the owner does: the
/// successor keeps the Agent's identity and Matrix ID, and so the room
/// membership a copy of a message reaches. An Agent is not funded twice in
/// one period, so this is done in the next one (`next_period`), where the
/// database's clock stays. Returns the successor's assignment, a verified
/// member of the Agent's room, which runs (an assignment's run control
/// starts running with durable intake). The computer reports `known` tokens
/// used when it confirms the fence.
async fn reserve_again(
    f: &Fixture,
    r: &crate::management_pool_types::PoolAgentRequest,
    m: &MatrixFixture,
    parts: &(
        crate::management_types::Admission,
        crate::management_allocation_types::ResourceGrantView,
    ),
    known: i64,
) -> PendingManagedAssignment {
    use crate::management_pool_types::ReallocatePoolAgent;
    let current = f
        .domain
        .pool_agent_request(&f.owner.p, &r.id)
        .await
        .unwrap();
    f.domain
        .stop_pool_agent(
            &f.owner.p,
            &r.id,
            RevokeInput {
                command_id: format!("stop_{}", r.id),
                expected_revision: current.revision,
            },
        )
        .await
        .unwrap();
    // Its computer confirms the fence.
    let d = poll(f).await;
    let AgentExecutorCommand::Fence(c) = &d.command else {
        panic!("expected fence")
    };
    let old = f
        .domain
        .managed_agent_assignment(&f.owner.p, &f.policy, &r.id)
        .await
        .unwrap()
        .unwrap();
    f.domain
        .record_managed_agent_executor_result(
            &f.owner.p,
            &f.policy,
            &c.command_id,
            AgentExecutorResultInput {
                command_digest: d.command_digest.clone(),
                token: d.token.clone(),
                receipt: AgentExecutorReceipt::Fence(ManagedAgentFenceReceipt {
                    version: 1,
                    command_id: c.command_id.clone(),
                    command_digest: d.command_digest.clone(),
                    reserve_command_digest: c.reserve_command_digest.clone(),
                    request_id: c.reserve_command.request_id.clone(),
                    agent_id: c.reserve_command.proposed_agent_id.clone(),
                    agent_reservation_id: Some(old.agent_reservation_id.clone()),
                    state: "fenced".into(),
                    fence_revision: 400,
                    ledger_revision: 400,
                    known_consumed_tokens: known,
                    retained_tokens: Some(c.reserve_command.requested_tokens),
                    usage_complete: false,
                    process_state: "stopped".into(),
                }),
            },
        )
        .await
        .unwrap();
    let at = next_period(f, &parts.0, &parts.1).await;
    let view = f
        .domain
        .pool_agent_request(&f.owner.p, &r.id)
        .await
        .unwrap();
    assert!(view.can_reallocate);
    let again = f
        .domain
        .reallocate_pool_agent(
            &f.owner.p,
            &f.policy,
            &r.id,
            ReallocatePoolAgent {
                command_id: format!("again_{}", r.id),
                expected_revision: view.revision,
                expected_grant_revision: view.current_grant_revision.unwrap(),
                renewal_mode: crate::recurring_quota::RenewalMode::Automatic,
            },
        )
        .await
        .unwrap();
    assert_ne!(again.id, r.id);
    assert_eq!((&again.agent_id, &again.room_id), (&r.agent_id, &r.room_id));
    let mut after = None;
    let d = loop {
        let d = f
            .domain
            .poll_managed_agent_executor(
                &f.owner.p,
                &f.policy,
                ExecutorPollInput {
                    after: after.clone(),
                },
            )
            .await
            .unwrap()
            .expect("the successor's reserve command");
        match &d.command {
            AgentExecutorCommand::Reserve(c) if c.request_id == again.id => break d,
            other => after = Some(id_of(other).to_owned()),
        }
    };
    let AgentExecutorCommand::Reserve(c) = &d.command else {
        unreachable!()
    };
    let assignment = f
        .domain
        .record_managed_agent_executor_result(
            &f.owner.p,
            &f.policy,
            &c.command_id,
            AgentExecutorResultInput {
                command_digest: d.command_digest.clone(),
                token: d.token.clone(),
                receipt: AgentExecutorReceipt::Reserve(ManagedAgentReservationReceipt {
                    version: 1,
                    command_id: c.command_id.clone(),
                    command_digest: d.command_digest.clone(),
                    request_id: c.request_id.clone(),
                    agent_id: c.proposed_agent_id.clone(),
                    allocation_id: c.allocation_id.clone(),
                    agent_reservation_id: Some(format!("child_{}", c.request_id)),
                    definition_digest: c.definition_digest.clone(),
                    state: "reserved".into(),
                    budget_revision: 1,
                    ledger_revision: 401,
                    allocated_tokens: c.requested_tokens,
                    retained_tokens: c.requested_tokens,
                    period_key: c.period_key.clone(),
                    reason: None,
                }),
            },
        )
        .await
        .unwrap()
        .assignment
        .unwrap();
    assert_ne!(assignment.id, old.id);
    assert_eq!(assignment.agent_id, old.agent_id);
    // Its room membership, verified as the first one was.
    let check = f
        .domain
        .poll_managed_agent_matrix(&f.owner.p, &f.policy, Default::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(check.command.reserve_command.request_id, again.id);
    let observation = ManagedAgentMatrixObservation {
        version: 1,
        command_id: check.command.command_id.clone(),
        command_digest: check.command_digest.clone(),
        assignment_id: assignment.id.clone(),
        agent_reservation_id: assignment.agent_reservation_id.clone(),
        reserve_command_digest: check.command.reserve_command_digest.clone(),
        reserve_receipt_digest: assignment.reserve_receipt_digest.clone(),
        observed_ledger_revision: 401,
        eligible: true,
        reason: None,
        valid_until_ms: check.command.expires_at_ms,
    };
    f.domain
        .record_managed_agent_matrix(
            &f.owner.p,
            &f.policy,
            &check.command.command_id,
            AgentMatrixResultInput {
                command_digest: check.command_digest,
                token: check.token,
                observation,
            },
        )
        .await
        .unwrap();
    // The Agent is still joined to the room, under the Matrix ID it keeps,
    // and so the check confirms the membership (`matrix_confirm`). The
    // fixture's Matrix server stamps what it shows with the real clock,
    // which is a period behind the database's here, so the check would
    // find it stale: what it records is written as it writes it.
    let joined = m.states.lock().unwrap()[&r.room_id].iter().any(|e| {
        e["type"] == "m.room.member"
            && e["state_key"] == check.command.puppet_mxid.as_str()
            && e["content"]["membership"] == "join"
    });
    assert!(joined);
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    assert_eq!(
        sql_query("UPDATE hagency_agent_v1.management_agent_matrix SET state='matrix_verified',verified_at_ms=$2,blocking_reason=NULL WHERE assignment_id=$1 AND state='authorized'")
            .bind::<Text, _>(&assignment.id)
            .bind::<BigInt, _>(at)
            .execute(&mut db)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        f.domain
            .managed_agent_matrix(&f.outsider.p, &f.policy, &again.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "matrix_verified"
    );
    assignment
}
fn id_of(c: &AgentExecutorCommand) -> &str {
    match c {
        AgentExecutorCommand::Reserve(c) => &c.command_id,
        AgentExecutorCommand::Fence(c) => &c.command_id,
        AgentExecutorCommand::RenewPeriod(c) => &c.command_id,
    }
}
/// Routes a message of the pool Agent's manager in its room.
async fn route(f: &Fixture, room: &str, m: &MatrixFixture, event: &str) {
    let event = crate::transport::RoutedEvent {
        event_id: event.into(),
        room_id: room.into(),
        sender_mxid: f.outsider.p.mxid.clone(),
        body: "Look into this".into(),
        mentioned_mxids: Default::default(),
        thread_root: None,
        encrypted: false,
        is_edit: false,
    };
    f.domain
        .route_shared_event(&f.policy, &event, now_ms(), &m.gateway)
        .await
        .unwrap();
}

/// The offer is read on the reservation a copy would meet: the Agent's
/// reservation that stands, not the one its message was given. A copy goes
/// to the Agent by its Matrix ID, which stays with the Agent when it is
/// reserved again. Here a pool Agent's reservation is fenced for good while
/// a message waits for it, and its pool's owner reserves the Agent again.
/// Its sender may send the message again while the successor serves, and
/// reads why not while it does not run.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_copy_is_offered_on_the_reservation_of_its_agent_that_stands() {
    let (f, r, _a, m, parts) = Box::pin(prepared_pool_parts(true, true, None, false)).await;
    let parts = parts.unwrap();
    let event = "$successor_waiting";
    route(&f, &r.room_id, &m, event).await;
    assert_eq!(
        status_of(&f, &r.room_id, &f.outsider.p, event).await,
        json!(["pending", null, null, false])
    );
    let next = Box::pin(reserve_again(&f, &r, &m, &parts, 0)).await;
    // Ended by the fence, and offered on the successor.
    assert_eq!(
        status_of(&f, &r.room_id, &f.outsider.p, event).await,
        json!([
            "blocked",
            "assignment_authority_changed",
            "assignment_authority_changed",
            true
        ])
    );
    assert_eq!(
        offer_of(&f, &r.room_id, &f.outsider.p, event).await,
        json!([true, null])
    );
    assert_eq!(
        offer_of(&f, &r.room_id, &f.owner.p, event).await,
        json!([false, null]),
        "never to anyone else"
    );
    f.domain
        .change_shared_run_control(
            &f.outsider.p,
            &f.policy,
            &next.id,
            intake_tests::change("pause_next", 1, "paused"),
            &m.gateway,
        )
        .await
        .unwrap();
    assert_eq!(
        offer_of(&f, &r.room_id, &f.outsider.p, event).await,
        json!([false, "agent_stopped"])
    );
    f.domain.reset_management_test_clock().await.unwrap();
}

/// Whether a copy would wait for an allowance is read on the reservation it
/// would meet too. A pool Agent spends its reservation's tokens, and a
/// message is blocked on that allowance; the reservation is fenced for good
/// and the Agent reserved again, with an allowance of its own, which an
/// Agent is given in a later period only. The message ended when its period
/// did, and is offered again, not said to wait for the spent allowance.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_copy_meets_the_allowance_of_the_reservation_that_stands() {
    let (f, r, _a, m, parts) = Box::pin(prepared_pool_parts(true, true, None, false)).await;
    let parts = parts.unwrap();
    let runtime = shared_poll(&f).await;
    let activity = save(&f, &runtime, "qualified", 101)
        .await
        .unwrap()
        .activity
        .unwrap();
    route(&f, &r.room_id, &m, "$allowance_work").await;
    let w = f
        .domain
        .poll_shared_work(
            &f.owner.p,
            &f.policy,
            activity.authority.clone(),
            &m.gateway,
        )
        .await
        .unwrap()
        .unwrap();
    let input = SharedWorkInput {
        authority: activity.authority,
        work_id: w.id.clone(),
        work_digest: allocation_digest(&w).unwrap(),
    };
    f.domain
        .acknowledge_shared_work(&f.owner.p, &f.policy, input.clone(), &m.gateway)
        .await
        .unwrap();
    assert!(
        f.domain
            .start_current_work(&f.owner.p, &f.policy, input, &m.gateway)
            .await
            .unwrap()
            .newly_started
    );
    // The work uses exactly the reservation's tokens.
    let tokens = runtime.command.reserve_command.requested_tokens;
    let t = work::ticket(&f, &runtime, &w).await;
    let mut result = work::outcome(&runtime, &w, &t, 211, "completed");
    result.receipt.known_consumed_tokens = tokens;
    result.receipt.retained_tokens = Some(tokens);
    f.domain
        .record_shared_work_result(&f.owner.p, &f.policy, &w.id, result)
        .await
        .unwrap();
    attempts::stop(&f, &runtime, 212).await;
    let event = "$allowance_blocked";
    route(&f, &r.room_id, &m, event).await;
    assert!(
        f.domain
            .poll_shared_demand(&f.owner.p, &f.policy, SharedDemandPollInput::default())
            .await
            .unwrap()
            .demand
            .is_none(),
        "blocked on allowance"
    );
    assert_eq!(
        status_of(&f, &r.room_id, &f.outsider.p, event).await,
        json!(["blocked", "budget_blocked", null, false])
    );
    Box::pin(reserve_again(&f, &r, &m, &parts, tokens)).await;
    assert_eq!(
        status_of(&f, &r.room_id, &f.outsider.p, event).await,
        json!(["expired", "event_expired", "event_expired", true])
    );
    assert_eq!(
        offer_of(&f, &r.room_id, &f.outsider.p, event).await,
        json!([true, null]),
        "the successor's allowance is its own"
    );
    f.domain.reset_management_test_clock().await.unwrap();
}

/// A message is answered in the period it arrived in. An encrypted one that
/// waits for its owner's daemon ends when its Agent's period turns, as one
/// in the clear sent with it does, read one claim window after the turn, not
/// a day later; and the daemon that reads it after the turn admits it with
/// that end, recorded at once.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn an_encrypted_message_ends_when_its_agents_period_turns() {
    let (f, r, a, m, parts) = Box::pin(prepared_pool_parts(true, true, None, false)).await;
    let parts = parts.unwrap();
    f.domain
        .observe_shared_daemon_protocol(&f.owner.p, true)
        .await
        .unwrap();
    let room = r.room_id.clone();
    route(&f, &room, &m, "$turn_clear").await;
    encrypted_room(&m, &room);
    let sealed = crate::transport::RoutedEvent {
        event_id: "$turn_sealed".into(),
        room_id: room.clone(),
        sender_mxid: f.outsider.p.mxid.clone(),
        body: String::new(),
        mentioned_mxids: Default::default(),
        thread_root: None,
        encrypted: true,
        is_edit: false,
    };
    f.domain
        .route_shared_event(&f.policy, &sealed, now_ms(), &m.gateway)
        .await
        .unwrap();
    let agent = a.agent_id.as_str();
    // Its state, reason and end: of the one in the clear as it is, of the
    // encrypted one if it is about the Agent.
    let ends = async || {
        let clear = agent_row(&f, &room, &f.outsider.p, "$turn_clear", agent).await;
        let sealed = if_mentioned(&f, &room, &f.outsider.p, "$turn_sealed", agent).await;
        (
            json!([clear["state"], clear["reason"], clear.get("endReason")]),
            json!([
                sealed[1]["state"],
                sealed[1]["reason"],
                sealed[1].get("endReason")
            ]),
        )
    };
    let waits = json!(["pending", null, null]);
    assert_eq!(ends().await, (waits.clone(), waits));
    // The period turns; the read is a minute after the turn (`next_period`),
    // well within the day of both.
    next_period(&f, &parts.0, &parts.1).await;
    let expired = json!(["expired", "event_expired", "event_expired"]);
    assert_eq!(ends().await, (expired.clone(), expired.clone()));
    // The daemon reads it now, and it is admitted ended.
    let handed = handed_out(&f.domain.shared_crypto_poll(&f.owner.p, None).await.unwrap());
    assert_eq!(handed, ["$turn_sealed"]);
    assert_eq!(
        confirm(&f, &m, &a.id, "$turn_sealed", true).await,
        json!({"confirmed": true})
    );
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    assert_eq!(
        recorded(&mut db, &a.id, "$turn_sealed").await,
        "expired/event_expired"
    );
    let row = agent_row(&f, &room, &f.outsider.p, "$turn_sealed", agent).await;
    assert_eq!(
        json!([row["state"], row["reason"], row.get("endReason")]),
        expired
    );
    f.domain.reset_management_test_clock().await.unwrap();
}

/// A stop ends every message that waits, but not one whose time was over
/// before it: that one keeps the end the status read before the stop
/// (`event_expired`), and the stop records it so. A message still within
/// its time ends at the stop (`explicit_stop`). An encrypted message that
/// no daemon has read has no record of its end: a stop after its time was
/// over turns the end read from `event_expired` into `explicit_stop`, the
/// one exception, as the design states.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_stop_leaves_the_end_of_a_message_whose_time_was_over() {
    use crate::identity::CLAIM_WINDOW_MS;
    let (f, r, _admin, a, m) = Box::pin(setup()).await;
    f.domain
        .observe_shared_daemon_protocol(&f.owner.p, true)
        .await
        .unwrap();
    let room = work::message(&f, &r, "scope").await.room_id;
    let agent = a.agent_id.as_str();
    let received = retain(&f, &r, &m, "time_over").await;
    retain(&f, &r, &m, "time_left").await;
    encrypted_room(&m, &room);
    sealed(&f, &r, &m, &a.id, "sealed_time_over").await;
    // The first one's time, and the encrypted one's day, ended a moment
    // after it arrived.
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(&format!(
        "ALTER TABLE hagency_agent_v1.management_shared_intake DISABLE TRIGGER USER;\
         UPDATE hagency_agent_v1.management_shared_intake SET expires_at_ms=received_at_ms+1 WHERE assignment_id='{id}' AND event_id='$time_over';\
         ALTER TABLE hagency_agent_v1.management_shared_intake ENABLE TRIGGER USER;\
         UPDATE hagency_agent_v1.management_shared_e2ee_candidates SET received_at_ms={moved} WHERE assignment_id='{id}' AND event_id='$sealed_time_over'",
        id = a.id,
        moved = received + 1 - 86_400_000,
    ))
    .await
    .unwrap();
    f.domain
        .set_management_test_clock(received + 1 + CLAIM_WINDOW_MS + 1_000)
        .await
        .unwrap();
    let end = async |event: &str| {
        let row = agent_row(&f, &room, &f.outsider.p, event, agent).await;
        let row = if row.get("ifMentioned").is_some() {
            row["ifMentioned"].clone()
        } else {
            row
        };
        json!([row["state"], row.get("endReason")])
    };
    let expired = json!(["expired", "event_expired"]);
    let stopped = json!(["cancelled", "explicit_stop"]);
    assert_eq!(end("$time_over").await, expired);
    assert_eq!(end("$time_left").await, json!(["pending", null]));
    assert_eq!(end("$sealed_time_over").await, expired);
    f.domain
        .change_shared_run_control(
            &f.outsider.p,
            &f.policy,
            &a.id,
            intake_tests::change("stop_time_over", 2, "paused"),
            &m.gateway,
        )
        .await
        .unwrap();
    assert_eq!(end("$time_over").await, expired, "the end read before");
    assert_eq!(
        recorded(&mut db, &a.id, "$time_over").await,
        "expired/event_expired"
    );
    assert_eq!(end("$time_left").await, stopped);
    assert_eq!(
        recorded(&mut db, &a.id, "$time_left").await,
        "cancelled/explicit_stop"
    );
    assert_eq!(end("$sealed_time_over").await, stopped, "the exception");
    f.domain.reset_management_test_clock().await.unwrap();
}

/// A record that a message was sent again says nothing while the message
/// waits: its row reads as before, also once its sender has recorded it,
/// in the clear and encrypted alike. Once the message ends without a turn,
/// the record withdraws the offer and says so to its sender.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_record_of_a_message_that_waits_says_nothing_until_it_ends() {
    let (f, r, _admin, a, m) = Box::pin(setup()).await;
    f.domain
        .observe_shared_daemon_protocol(&f.owner.p, true)
        .await
        .unwrap();
    let room = work::message(&f, &r, "scope").await.room_id;
    let agent = a.agent_id.as_str();
    let mxid = read_matrix(&f, &r).await.puppet_mxid;
    in_the_clear(&f, &r, &m, "waits_recorded").await;
    encrypted_room(&m, &room);
    sealed(&f, &r, &m, &a.id, "sealed_waits_recorded").await;
    let record = async |event: &str| {
        f.domain
            .record_shared_sent_again(
                &f.outsider.p,
                serde_json::from_value(json!({"roomId": room, "eventId": event, "copyEventId": "$early_copy", "agents": [mxid]}))
                    .unwrap(),
            )
            .await
            .unwrap()["recorded"]
            .clone()
    };
    // What its sender reads of it: its state, the end it would have if it is
    // about the Agent, whether it is offered, why not, and the record.
    let read = async |event: &str| {
        let row = agent_row(&f, &room, &f.outsider.p, event, agent).await;
        let said = if row.get("ifMentioned").is_some() {
            let mut said = row["ifMentioned"].clone();
            said["canSendAgain"] = row["canSendAgainIfMentioned"].clone();
            said
        } else {
            row.clone()
        };
        json!([
            said["state"],
            said.get("endReason"),
            said["canSendAgain"],
            said.get("notOfferedBecause"),
            row.get("sentAgain")
        ])
    };
    for event in ["$waits_recorded", "$sealed_waits_recorded"] {
        let before = read(event).await;
        assert_eq!(
            before,
            json!(["pending", null, false, null, null]),
            "{event}"
        );
        assert_eq!(record(event).await, json!([mxid]), "{event}");
        assert_eq!(read(event).await, before, "{event}: nothing until it ends");
    }
    for (command, revision, mode) in [
        ("stop_recorded", 2, "paused"),
        ("run_recorded", 3, "running"),
    ] {
        f.domain
            .change_shared_run_control(
                &f.outsider.p,
                &f.policy,
                &a.id,
                intake_tests::change(command, revision, mode),
                &m.gateway,
            )
            .await
            .unwrap();
    }
    for event in ["$waits_recorded", "$sealed_waits_recorded"] {
        assert_eq!(
            read(event).await,
            json!(["cancelled", "explicit_stop", false, null, true]),
            "{event}: ended, and sent again"
        );
    }
}

/// The record of an encrypted message is kept for seven days, and the status
/// lists it while it is kept, never after that: also while no later
/// encrypted message has deleted the record yet. Nor is it handed out to be
/// read.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn an_encrypted_message_is_listed_for_seven_days_and_no_longer() {
    let (f, r, _admin, a, m) = Box::pin(setup()).await;
    f.domain
        .observe_shared_daemon_protocol(&f.owner.p, true)
        .await
        .unwrap();
    let room = work::message(&f, &r, "scope").await.room_id;
    encrypted_room(&m, &room);
    sealed(&f, &r, &m, &a.id, "kept_a_week").await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    let age = async |db: &mut AsyncPgConnection, by: i64| {
        sql_query("UPDATE hagency_agent_v1.management_shared_e2ee_candidates SET received_at_ms=received_at_ms-$2 WHERE assignment_id=$1")
            .bind::<Text, _>(&a.id)
            .bind::<BigInt, _>(by)
            .execute(db)
            .await
            .unwrap();
    };
    let listed = async || {
        let query = serde_json::from_value(json!({"roomId": room})).unwrap();
        let read = f
            .domain
            .shared_approvals(&f.outsider.p, query)
            .await
            .unwrap();
        read["executions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["eventId"] == "$kept_a_week")
            .count()
    };
    // A minute before its seven days are over, it is listed, ended.
    age(&mut db, 7 * 86_400_000 - 60_000).await;
    assert_eq!(listed().await, 1);
    assert_eq!(
        if_mentioned(&f, &room, &f.outsider.p, "$kept_a_week", &a.agent_id).await[1]["state"],
        "expired"
    );
    // A minute after, it is not, though its record is still there.
    age(&mut db, 120_000).await;
    assert_eq!(listed().await, 0);
    assert_eq!(
        sql_query("SELECT count(*)::bigint AS count FROM hagency_agent_v1.management_shared_e2ee_candidates WHERE assignment_id=$1")
            .bind::<Text, _>(&a.id)
            .get_result::<Count>(&mut db)
            .await
            .unwrap()
            .count,
        1
    );
    assert!(handed_out(&f.domain.shared_crypto_poll(&f.owner.p, None).await.unwrap()).is_empty());
}

/// While an Agent of an encrypted room is stopped, its owner's computer is
/// given none of the room's messages to read for it; and when the Agent
/// runs again, its new device has no keys for the messages sent before it
/// existed, so its computer leaves them unread. A message whose rows are all
/// such candidates takes no place among the room's 16: the newest 16 of them
/// are listed besides. So, once the computer of an Agent that runs has read
/// them, messages about no Agent no longer push out one about it, as they
/// would without the stopped Agent.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn messages_no_computer_will_read_take_no_place_among_the_sixteen() {
    let (f, r, admin, a, m) = Box::pin(setup()).await;
    let (_, stopped) = Box::pin(work::another_assignment(&f, &r, &admin, &m, 2)).await;
    let control = async |id: &str, command: &str, mode: &str| {
        let revision = f
            .domain
            .shared_run_control(&f.outsider.p, id)
            .await
            .unwrap()
            .revision;
        f.domain
            .change_shared_run_control(
                &f.outsider.p,
                &f.policy,
                id,
                intake_tests::change(command, revision, mode),
                &m.gateway,
            )
            .await
            .unwrap();
    };
    control(&stopped.id, "stop_other", "paused").await;
    f.domain
        .observe_shared_daemon_protocol(&f.owner.p, true)
        .await
        .unwrap();
    let room = work::message(&f, &r, "scope").await.room_id;
    encrypted_room(&m, &room);
    sealed(&f, &r, &m, &a.id, "for_runner").await;
    for n in 0..17 {
        sealed(&f, &r, &m, &a.id, &format!("chat_{n:02}")).await;
    }
    // The computer of the Agent that runs reads them all: one is about it.
    loop {
        let handed = handed_out(&f.domain.shared_crypto_poll(&f.owner.p, None).await.unwrap());
        if handed.is_empty() {
            break;
        }
        for event in handed {
            confirm(&f, &m, &a.id, &event, event == "$for_runner").await;
        }
    }
    // The messages listed, and the rows of the one about the Agent that runs.
    let listed = async |reader: &Principal| {
        let query = serde_json::from_value(json!({"roomId": room})).unwrap();
        let read = f.domain.shared_approvals(reader, query).await.unwrap();
        let rows = read["executions"].as_array().unwrap().clone();
        let mut messages: Vec<String> = rows
            .iter()
            .map(|row| row["eventId"].as_str().unwrap().to_owned())
            .collect();
        messages.dedup();
        let mut agents: Vec<String> = rows
            .iter()
            .filter(|row| row["eventId"] == "$for_runner")
            .map(|row| row["agentId"].as_str().unwrap().to_owned())
            .collect();
        agents.sort();
        (messages, agents)
    };
    let mut both = vec![a.agent_id.clone(), stopped.agent_id.clone()];
    both.sort();
    // The 16 newest messages that no computer will read for the stopped
    // Agent, and besides them the one about the Agent that runs, with both
    // of its rows.
    let mut expected: Vec<String> = (1..17).rev().map(|n| format!("$chat_{n:02}")).collect();
    expected.push("$for_runner".into());
    for reader in [&f.outsider.p, &f.owner.p] {
        assert_eq!(listed(reader).await, (expected.clone(), both.clone()));
    }
    // Run again, the stopped Agent's computer is given them to read, and,
    // with a device that has no keys for them, leaves them unread: they take
    // no place among the 16 still.
    control(&stopped.id, "run_other", "running").await;
    let handed = handed_out(&f.domain.shared_crypto_poll(&f.owner.p, None).await.unwrap());
    assert!(handed.contains(&"$chat_00".to_owned()), "{handed:?}");
    for reader in [&f.outsider.p, &f.owner.p] {
        assert_eq!(listed(reader).await, (expected.clone(), both.clone()));
    }
}

/// A client records a copy again after a restart. When every Agent the
/// message could be recorded for has the record, the answer is read without
/// the domain writer, which renewals of running work wait for: it is given
/// while another holds that writer, which a new record waits for.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_record_made_again_is_answered_without_the_domain_writer() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let room = work::message(&f, &r, "scope").await.room_id;
    let mxid = read_matrix(&f, &r).await.puppet_mxid;
    retain(&f, &r, &m, "recorded_once").await;
    retain(&f, &r, &m, "recorded_later").await;
    let record = async |event: &str| {
        f.domain
            .record_shared_sent_again(
                &f.outsider.p,
                serde_json::from_value(json!({"roomId": room, "eventId": event, "copyEventId": "$copy_after_restart", "agents": [mxid, "@nobody:example.test"]}))
                    .unwrap(),
            )
            .await
    };
    assert_eq!(
        record("$recorded_once").await.unwrap()["recorded"],
        json!([mxid])
    );
    let mut held = AsyncPgConnection::establish(&f.url).await.unwrap();
    held.batch_execute("BEGIN; SELECT pg_advisory_xact_lock(5210750088328904)")
        .await
        .unwrap();
    let again = record("$recorded_once").await;
    let new = record("$recorded_later").await;
    held.batch_execute("ROLLBACK").await.unwrap();
    assert_eq!(again.unwrap()["recorded"], json!([mxid]));
    assert!(
        matches!(new, Err(crate::Error::Unavailable("domain_writer_busy"))),
        "{new:?}"
    );
    assert_eq!(
        record("$recorded_later").await.unwrap()["recorded"],
        json!([mxid])
    );
}

/// A budget applied after v2 started a message that no work was given for
/// ends it (`head_changed`, read with the `endReason` `budget_applied`), and
/// its status reads that end before the budget poll has recorded it. A stop
/// keeps that end: it records it first, as the poll would, in the budget
/// queue's record as well, so that the queue moves past the message.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_stop_keeps_the_end_an_applied_budget_gave_a_started_message() {
    let (mut f, r, admin, a, m) = Box::pin(setup()).await;
    f.policy = f
        .policy
        .clone()
        .with_agent_budget_deltas(true)
        .with_shared_budget_execution(true);
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "retired_start").await;
    let started = demand(&f).await;
    assert_eq!(started.offer.event_id, "$retired_start");
    start_lapsed(&f, &m, &started, start_input(&started, &d, &stopped)).await;
    let room = work::message(&f, &r, "scope").await.room_id;
    budget_tests::apply_delta(&f, &r, &admin, 25, 230).await;
    // Its state, reason and end, as its sender reads them.
    let end = async || {
        let read = status_of(&f, &room, &f.outsider.p, "$retired_start").await;
        json!([read[0], read[1], read[2]])
    };
    let retired = json!(["blocked", "head_changed", "budget_applied"]);
    // Read before any budget poll: ended, and not yet recorded.
    assert_eq!(end().await, retired);
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    assert_eq!(recorded(&mut db, &a.id, "$retired_start").await, "pending/");
    let revision = f
        .domain
        .shared_run_control(&f.outsider.p, &a.id)
        .await
        .unwrap()
        .revision;
    f.domain
        .change_shared_run_control(
            &f.outsider.p,
            &f.policy,
            &a.id,
            intake_tests::change("stop_retired_start", revision, "paused"),
            &m.gateway,
        )
        .await
        .unwrap();
    assert_eq!(end().await, retired, "the end read before the stop");
    assert_eq!(
        recorded(&mut db, &a.id, "$retired_start").await,
        "blocked/head_changed"
    );
    assert_eq!(
        sql_query("SELECT count(*)::bigint AS count FROM hagency_agent_v1.management_shared_budget_demand_terminals WHERE demand_id=$1 AND reason='head_changed'")
            .bind::<Text, _>(&started.offer.demand_id)
            .get_result::<Count>(&mut db)
            .await
            .unwrap()
            .count,
        1
    );
}

/// An Agent whose calendar cannot be read (one stored with a time zone
/// that the time zone database no longer knows, say) does not keep its
/// room's status from being read: it is read as an Agent without periods,
/// its messages without their period end, and the room's other messages
/// as ever. A stop of that Agent goes ahead, and ends at the stop what
/// waits.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn an_agent_whose_calendar_cannot_be_read_leaves_its_room_readable() {
    let (f, r, admin, a, m) = Box::pin(setup()).await;
    let (second, lost) = Box::pin(work::another_assignment(&f, &r, &admin, &m, 2)).await;
    f.domain
        .observe_shared_daemon_protocol(&f.owner.p, true)
        .await
        .unwrap();
    let room = work::message(&f, &r, "scope").await.room_id;
    assert_eq!(work::message(&f, &second, "scope").await.room_id, room);
    retain(&f, &r, &m, "calendar_kept").await;
    retain(&f, &second, &m, "calendar_lost").await;
    // The state, reason and end of a message to the first Agent (`kept`)
    // and of one to the second (`lost`).
    let read = async |event: &str, agent: &str| {
        let row = agent_row(&f, &room, &f.outsider.p, event, agent).await;
        json!([row["state"], row["reason"], row.get("endReason")])
    };
    let kept = async || read("$calendar_kept", &a.agent_id).await;
    let lost_row = async || read("$calendar_lost", &lost.agent_id).await;
    let waits = json!(["pending", null, null]);
    assert_eq!(kept().await, waits);
    assert_eq!(lost_row().await, waits);
    // The second Agent's calendar names a time zone that no time zone
    // database knows. Only its own owner's reads and polls meet it.
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("INSERT INTO hagency_agent_v1.management_agent_recurring_terms(request_id,calendar,renewal_mode) SELECT request_id,$2,'owner' FROM hagency_agent_v1.management_shared_assignments WHERE id=$1")
        .bind::<Text, _>(&lost.id)
        .bind::<Text, _>(r#"{"cadence":"daily","timeZone":"Mars/Olympus_Mons"}"#)
        .execute(&mut db)
        .await
        .unwrap();
    assert_eq!(kept().await, waits);
    assert_eq!(lost_row().await, waits);
    let revision = f
        .domain
        .shared_run_control(&f.outsider.p, &lost.id)
        .await
        .unwrap()
        .revision;
    f.domain
        .change_shared_run_control(
            &f.outsider.p,
            &f.policy,
            &lost.id,
            intake_tests::change("stop_calendar_lost", revision, "paused"),
            &m.gateway,
        )
        .await
        .unwrap();
    assert_eq!(
        lost_row().await,
        json!(["cancelled", "explicit_stop", "explicit_stop"])
    );
    assert_eq!(
        recorded(&mut db, &lost.id, "$calendar_lost").await,
        "cancelled/explicit_stop"
    );
    assert_eq!(kept().await, waits);
}

/// The time bound stops a process whose message no work was given for, and
/// ends that message, but not one whose time was over before it: as a stop
/// does, it records first the end the status already reads
/// (`event_expired`), and leaves it.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn the_time_bound_leaves_the_end_of_a_message_whose_time_was_over() {
    let (f, r, _admin, a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "bound_time_over").await;
    let lost = demand(&f).await;
    assert_eq!(lost.offer.event_id, "$bound_time_over");
    let issued = f
        .domain
        .start_shared_demand(
            &f.owner.p,
            &f.policy,
            &lost.offer.demand_id,
            start_input(&lost, &d, &stopped),
            &m.gateway,
        )
        .await
        .unwrap();
    // Its process reports, then falls silent before the message is given
    // to it.
    let activity = record(&f, &issued, attempts::result(&issued, "qualified", 203))
        .await
        .unwrap()
        .activity
        .unwrap();
    wait_until(&f, issued.command.expires_at_ms.max(activity.expires_at_ms)).await;
    let due = issued.command.expires_at_ms + 30_000 + 180_000 + 1_000;
    // The message's 24 hours ended a moment after it arrived.
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(&format!(
        "ALTER TABLE hagency_agent_v1.management_shared_intake DISABLE TRIGGER USER;\
         UPDATE hagency_agent_v1.management_shared_intake SET expires_at_ms=received_at_ms+1 WHERE assignment_id='{}' AND event_id='$bound_time_over';\
         ALTER TABLE hagency_agent_v1.management_shared_intake ENABLE TRIGGER USER",
        a.id,
    ))
    .await
    .unwrap();
    f.domain.set_management_test_clock(due).await.unwrap();
    let room = work::message(&f, &r, "scope").await.room_id;
    let end = async || {
        let read = status_of(&f, &room, &f.outsider.p, "$bound_time_over").await;
        json!([read[0], read[1], read[2]])
    };
    let expired = json!(["expired", "event_expired", "event_expired"]);
    assert_eq!(end().await, expired);
    assert_eq!(
        recorded(&mut db, &a.id, "$bound_time_over").await,
        "pending/"
    );
    for _ in 0..64 {
        f.domain.sweep_shared_attempt_timeouts().await.unwrap();
        if runtime_state(&f, &issued.command.command_id).await.0 == "stopped" {
            break;
        }
    }
    assert_eq!(
        runtime_state(&f, &issued.command.command_id).await.0,
        "stopped"
    );
    assert_eq!(end().await, expired, "the end read before the time bound");
    assert_eq!(
        recorded(&mut db, &a.id, "$bound_time_over").await,
        "expired/event_expired"
    );
    f.domain.reset_management_test_clock().await.unwrap();
}

/// What keeps the time bound from recording the ends a poll would record
/// (here a database failure) does not keep it from stopping the process:
/// those ends are recorded under a savepoint of their own, which is rolled
/// back alone, with a warning, and the time bound ends what still waits,
/// as before.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn the_time_bound_stops_a_process_whose_ends_cannot_be_recorded() {
    let (f, r, _admin, a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "bound_refused").await;
    let lost = demand(&f).await;
    assert_eq!(lost.offer.event_id, "$bound_refused");
    let issued = f
        .domain
        .start_shared_demand(
            &f.owner.p,
            &f.policy,
            &lost.offer.demand_id,
            start_input(&lost, &d, &stopped),
            &m.gateway,
        )
        .await
        .unwrap();
    let activity = record(&f, &issued, attempts::result(&issued, "qualified", 203))
        .await
        .unwrap()
        .activity
        .unwrap();
    wait_until(&f, issued.command.expires_at_ms.max(activity.expires_at_ms)).await;
    let due = issued.command.expires_at_ms + 30_000 + 180_000 + 1_000;
    // Its 24 hours are over, and the database refuses to record that end
    // for this Agent (the tests share a database: only its rows, and only
    // until the time bound has run).
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(&format!(
        "ALTER TABLE hagency_agent_v1.management_shared_intake DISABLE TRIGGER USER;\
         UPDATE hagency_agent_v1.management_shared_intake SET expires_at_ms=received_at_ms+1 WHERE assignment_id='{id}' AND event_id='$bound_refused';\
         ALTER TABLE hagency_agent_v1.management_shared_intake ENABLE TRIGGER USER;\
         CREATE FUNCTION hagency_agent_v1.test_refuse_expiry() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'test_refuse_expiry'; END $$;\
         CREATE TRIGGER test_refuse_expiry BEFORE UPDATE ON hagency_agent_v1.management_shared_intake FOR EACH ROW WHEN (NEW.state='expired' AND NEW.assignment_id='{id}') EXECUTE FUNCTION hagency_agent_v1.test_refuse_expiry()",
        id = a.id,
    ))
    .await
    .unwrap();
    f.domain.set_management_test_clock(due).await.unwrap();
    for _ in 0..64 {
        // Other steps of the pass that record the same end fail, and the
        // pass says so; the stop does not.
        let _ = f.domain.sweep_shared_attempt_timeouts().await;
        if runtime_state(&f, &issued.command.command_id).await.0 == "stopped" {
            break;
        }
    }
    db.batch_execute(
        "DROP TRIGGER test_refuse_expiry ON hagency_agent_v1.management_shared_intake;\
         DROP FUNCTION hagency_agent_v1.test_refuse_expiry()",
    )
    .await
    .unwrap();
    assert_eq!(
        runtime_state(&f, &issued.command.command_id).await.0,
        "stopped"
    );
    assert_eq!(
        recorded(&mut db, &a.id, "$bound_refused").await,
        "blocked/head_changed"
    );
    f.domain.reset_management_test_clock().await.unwrap();
}

/// A computer's report that it cannot start a message (its block) comes
/// too late for one whose time was over: the ends a poll would record are
/// worked out first, the block is refused as no longer current, and the
/// message keeps the end its status already read. The refused call records
/// nothing; the next poll records that end.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_block_leaves_the_end_of_a_message_whose_time_was_over() {
    use crate::identity::CLAIM_WINDOW_MS;
    let (f, r, _admin, a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    attempts::stop(&f, &d, 201).await;
    let received = retain(&f, &r, &m, "block_time_over").await;
    let o = demand(&f).await;
    assert_eq!(o.offer.event_id, "$block_time_over");
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(&format!(
        "ALTER TABLE hagency_agent_v1.management_shared_intake DISABLE TRIGGER USER;\
         UPDATE hagency_agent_v1.management_shared_intake SET expires_at_ms=received_at_ms+1 WHERE assignment_id='{}' AND event_id='$block_time_over';\
         ALTER TABLE hagency_agent_v1.management_shared_intake ENABLE TRIGGER USER",
        a.id,
    ))
    .await
    .unwrap();
    f.domain
        .set_management_test_clock(received + 1 + CLAIM_WINDOW_MS + 1_000)
        .await
        .unwrap();
    let room = work::message(&f, &r, "scope").await.room_id;
    let end = async || {
        let read = status_of(&f, &room, &f.outsider.p, "$block_time_over").await;
        json!([read[0], read[1], read[2]])
    };
    let expired = json!(["expired", "event_expired", "event_expired"]);
    assert_eq!(end().await, expired);
    let refused = f
        .domain
        .block_shared_demand(
            &f.owner.p,
            &o.offer.demand_id,
            SharedDemandBlockInput {
                demand_digest: o.demand_digest.clone(),
                expected_control_revision: o.offer.control_revision,
                reason: "usage_unrepresentable".into(),
                budget: None,
                retries: false,
                reoffers: false,
            },
        )
        .await;
    assert!(
        matches!(
            refused,
            Err(crate::Error::Conflict("shared_demand_not_current"))
        ),
        "{refused:?}"
    );
    assert_eq!(end().await, expired, "the end read before the block");
    assert_eq!(
        recorded(&mut db, &a.id, "$block_time_over").await,
        "pending/"
    );
    f.domain.reset_management_test_clock().await.unwrap();
}

/// The message `event` of assignment `a` has its 24 hours over a moment
/// after it arrived (`time`), or arrived in the UTC day before the one of
/// `at` (`period`), with every user trigger of the table held off for the
/// change. Its Agent's periods are UTC days once `periods` is called.
async fn ended_in(
    db: &mut AsyncPgConnection,
    a: &PendingManagedAssignment,
    event: &str,
    case: &str,
    at: i64,
) {
    let change = match case {
        "time" => "expires_at_ms=received_at_ms+1".to_owned(),
        "period" => format!("received_at_ms={}", at - at.rem_euclid(86_400_000) - 1_000),
        _ => unreachable!("{case}"),
    };
    db.batch_execute(&format!(
        "ALTER TABLE hagency_agent_v1.management_shared_intake DISABLE TRIGGER USER;\
         UPDATE hagency_agent_v1.management_shared_intake SET {change} WHERE assignment_id='{}' AND event_id='{event}';\
         ALTER TABLE hagency_agent_v1.management_shared_intake ENABLE TRIGGER USER",
        a.id,
    ))
    .await
    .unwrap();
}
async fn periods(db: &mut AsyncPgConnection, a: &PendingManagedAssignment) {
    sql_query("INSERT INTO hagency_agent_v1.management_agent_recurring_terms(request_id,calendar,renewal_mode) SELECT request_id,$2,'owner' FROM hagency_agent_v1.management_shared_assignments WHERE id=$1")
        .bind::<Text, _>(&a.id)
        .bind::<Text, _>(r#"{"cadence":"daily","timeZone":"UTC"}"#)
        .execute(db)
        .await
        .unwrap();
}

/// The same in the budget's queue: a block that comes after the message's
/// 24 hours or its period are over is refused as no longer current, as its
/// start would be, and the message keeps the end its status already read.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_budget_block_leaves_the_end_of_a_message_whose_time_was_over() {
    use crate::identity::CLAIM_WINDOW_MS;
    use crate::management_shared_budget_types::SharedBudgetDemandBlockInput;
    for case in ["time", "period"] {
        let (mut f, r, admin, a, m) = Box::pin(setup()).await;
        f.policy = f
            .policy
            .clone()
            .with_agent_budget_deltas(true)
            .with_shared_budget_execution(true);
        let event = format!("budget_block_{case}_over");
        let (d, _) = qualify(&f).await;
        attempts::stop(&f, &d, 201).await;
        let received = retain(&f, &r, &m, &event).await;
        let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
        // The message of the `period` case arrived in the day before
        // (its 24 hours not over), before its Agent's periods were known.
        if case == "period" {
            ended_in(&mut db, &a, &format!("${event}"), case, received).await;
        }
        budget_tests::apply_delta(&f, &r, &admin, 25, 230).await;
        let o = f
            .domain
            .poll_shared_budget_demand(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .demand
            .expect("the message is offered");
        assert_eq!(o.offer.event_id, format!("${event}"));
        if case == "time" {
            ended_in(&mut db, &a, &format!("${event}"), case, received).await;
            f.domain
                .set_management_test_clock(received + 1 + CLAIM_WINDOW_MS + 1_000)
                .await
                .unwrap();
        } else {
            periods(&mut db, &a).await;
        }
        let room = work::message(&f, &r, "scope").await.room_id;
        let end = async || {
            let read = status_of(&f, &room, &f.outsider.p, &format!("${event}")).await;
            json!([read[0], read[1], read[2]])
        };
        let expired = json!(["expired", "event_expired", "event_expired"]);
        assert_eq!(end().await, expired, "{case}");
        let refused = f
            .domain
            .block_shared_budget_demand(
                &f.owner.p,
                &o.offer.demand_id,
                SharedBudgetDemandBlockInput {
                    demand_digest: o.demand_digest.clone(),
                    expected_control_revision: o.offer.control_revision,
                    original_block: o.original_block.clone(),
                    execution_budget: o.execution_budget.clone(),
                    reason: "usage_unrepresentable".into(),
                    budget: None,
                },
            )
            .await;
        assert!(
            matches!(
                refused,
                Err(crate::Error::Conflict("shared_demand_not_current"))
            ),
            "{case}: {refused:?}"
        );
        assert_eq!(
            end().await,
            expired,
            "{case}: the end read before the block"
        );
        f.domain.reset_management_test_clock().await.unwrap();
    }
}

/// The time bound in the budget's queue: it stops a process the queue
/// started for a message that v2 had blocked on allowance, whose intake the
/// ends a poll records leave as it is, and keeps the end the status already
/// reads for that message. Its 24 hours or its period over, it records the
/// end the budget poll records (`expired`); its room binding gone, it
/// records none, and the message keeps that end; its computer reads it,
/// once its process has stopped, as `head_changed`, so that it keeps an end
/// rather than send its start again.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn the_time_bound_leaves_the_end_of_a_budget_message_that_had_ended() {
    use crate::management_shared_budget_types::{
        SharedBudgetAttemptStartInput, SharedBudgetDemandStartInput,
    };
    let expired = json!(["expired", "event_expired", "event_expired"]);
    let gone = json!([
        "cancelled",
        "room_authority_changed",
        "room_authority_changed"
    ]);
    for (case, read, kept) in [
        ("time", &expired, Some("expired")),
        ("period", &expired, Some("expired")),
        ("room", &gone, None),
    ] {
        let (mut f, r, admin, a, m) = Box::pin(setup()).await;
        f.policy = f
            .policy
            .clone()
            .with_agent_budget_deltas(true)
            .with_shared_budget_execution(true);
        let event = format!("budget_bound_{case}");
        let (d, _) = qualify(&f).await;
        let stopped = attempts::stop(&f, &d, 201).await;
        retain(&f, &r, &m, &event).await;
        // v2 blocks it on allowance; then a budget is applied, and the
        // budget's queue starts it.
        let v2 = demand(&f).await;
        let mut start = attempts::start(&d, &stopped);
        start.budget_observation.retained_tokens = 100;
        start.budget_observation.remaining_tokens = 0;
        f.domain
            .block_shared_demand(
                &f.owner.p,
                &v2.offer.demand_id,
                SharedDemandBlockInput {
                    demand_digest: v2.demand_digest.clone(),
                    expected_control_revision: v2.offer.control_revision,
                    reason: "budget_blocked".into(),
                    budget: Some(start.budget_observation.clone()),
                    retries: false,
                    reoffers: false,
                },
            )
            .await
            .unwrap();
        let pin = budget_tests::apply_delta(&f, &r, &admin, 25, 230).await;
        let offered = f
            .domain
            .poll_shared_budget_demand(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .demand
            .expect("the blocked message is offered");
        assert_eq!(offered.offer.event_id, format!("${event}"));
        let mut budget = start.budget_observation;
        budget.observed_ledger_revision = 231;
        budget.allocated_tokens = 125;
        budget.remaining_tokens = 25;
        let issued = f
            .domain
            .start_shared_budget_demand(
                &f.owner.p,
                &f.policy,
                &offered.offer.demand_id,
                SharedBudgetDemandStartInput {
                    demand_digest: offered.demand_digest.clone(),
                    expected_control_revision: offered.offer.control_revision,
                    original_block: offered.original_block.clone(),
                    start: SharedBudgetAttemptStartInput {
                        web_search: false,
                        tool_policy: None,
                        start_intent_id: start.start_intent_id,
                        assignment_id: a.id.clone(),
                        predecessor: start.predecessor,
                        execution_budget: pin,
                        budget_observation: budget,
                    },
                },
                &m.gateway,
            )
            .await
            .unwrap();
        // Its process reports, then falls silent before the message is
        // given to it.
        let activity = f
            .domain
            .record_shared_budget_attempt_process(
                &f.owner.p,
                &f.policy,
                &issued.command.command_id,
                budget_tests::evidence(&issued, "qualified", 240),
            )
            .await
            .unwrap()
            .activity
            .unwrap();
        wait_until(&f, issued.command.expires_at_ms.max(activity.expires_at_ms)).await;
        let due = issued.command.expires_at_ms + 30_000 + 180_000 + 1_000;
        let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
        if case == "room" {
            binding_left(&f, &a, &format!("${event}")).await;
        } else {
            ended_in(&mut db, &a, &format!("${event}"), case, due).await;
            if case == "period" {
                periods(&mut db, &a).await;
            }
        }
        f.domain.set_management_test_clock(due).await.unwrap();
        let room = work::message(&f, &r, "scope").await.room_id;
        let end = async || {
            let read = status_of(&f, &room, &f.outsider.p, &format!("${event}")).await;
            json!([read[0], read[1], read[2]])
        };
        assert_eq!(&end().await, read, "{case}");
        // What its computer reads: until the time bound stops its process,
        // the start it committed. (The other cases move the message's own
        // times, which its offer no longer matches then.)
        let executor = async || {
            f.domain
                .recover_shared_budget_demand(
                    &f.owner.p,
                    &offered.offer.demand_id,
                    SharedDemandRecoverInput {
                        demand_digest: offered.demand_digest.clone(),
                        retries: false,
                        reoffers: false,
                    },
                )
                .await
                .unwrap()
                .state
        };
        if case == "room" {
            assert_eq!(executor().await, "start_committed");
        }
        for _ in 0..64 {
            f.domain.sweep_shared_attempt_timeouts().await.unwrap();
            if runtime_state(&f, &issued.command.command_id).await.0 == "stopped" {
                break;
            }
        }
        assert_eq!(
            runtime_state(&f, &issued.command.command_id).await.0,
            "stopped",
            "{case}"
        );
        assert_eq!(
            &end().await,
            read,
            "{case}: the end read before the time bound"
        );
        let recorded = sql_query("SELECT reason AS payload FROM hagency_agent_v1.management_shared_budget_demand_terminals WHERE demand_id=$1")
            .bind::<Text, _>(&offered.offer.demand_id)
            .load::<Payload>(&mut db)
            .await
            .unwrap()
            .pop()
            .map(|p| p.payload);
        assert_eq!(recorded.as_deref(), kept, "{case}");
        // Its computer reads it as ended: `head_changed`, which records
        // nothing, so the status keeps its end. Still so once its 24 hours
        // are over too.
        if case == "room" {
            assert_eq!(executor().await, "head_changed");
            assert_eq!(&end().await, read, "the end read after that");
            f.domain
                .set_management_test_clock(due + 86_400_000)
                .await
                .unwrap();
            assert_eq!(executor().await, "head_changed", "a day later");
        }
        f.domain.reset_management_test_clock().await.unwrap();
    }
}

/// An Agent whose calendar cannot be read does not keep the demand polls
/// of its computer from offering the other Agents' messages: both polls
/// pass over it, its messages still wait, and a message to it is still
/// taken in.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn demand_polls_pass_over_an_agent_whose_calendar_cannot_be_read() {
    for budget in [false, true] {
        let (mut f, r, admin, a, m) = Box::pin(setup()).await;
        if budget {
            f.policy = f
                .policy
                .clone()
                .with_agent_budget_deltas(true)
                .with_shared_budget_execution(true);
        }
        let (d, _) = qualify(&f).await;
        attempts::stop(&f, &d, 201).await;
        let (second, b) = Box::pin(work::another_assignment(&f, &r, &admin, &m, 2)).await;
        let runtime = shared_poll(&f).await;
        assert_eq!(runtime.command.assignment_id, b.id);
        save(&f, &runtime, "qualified", 310).await.unwrap();
        attempts::stop(&f, &runtime, 311).await;
        // Each pass has event IDs of its own.
        let event = |name: &str| format!("calendar_{name}_{budget}");
        retain(&f, &r, &m, &event("a")).await;
        retain(&f, &second, &m, &event("b")).await;
        if budget {
            budget_tests::apply_delta(&f, &r, &admin, 25, 330).await;
            budget_tests::apply_delta(&f, &second, &admin, 25, 340).await;
        }
        // The polls go by assignment id. The first Agent's calendar names
        // a time zone that no time zone database knows.
        let ((lost, lost_request, lost_event), other) = if a.id < b.id {
            ((&a.id, &r, event("a")), event("b"))
        } else {
            ((&b.id, &second, event("b")), event("a"))
        };
        let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
        sql_query("INSERT INTO hagency_agent_v1.management_agent_recurring_terms(request_id,calendar,renewal_mode) SELECT request_id,$2,'owner' FROM hagency_agent_v1.management_shared_assignments WHERE id=$1")
            .bind::<Text, _>(lost)
            .bind::<Text, _>(r#"{"cadence":"daily","timeZone":"Mars/Olympus_Mons"}"#)
            .execute(&mut db)
            .await
            .unwrap();
        let offered = if budget {
            f.domain
                .poll_shared_budget_demand(&f.owner.p, &f.policy, ExecutorPollInput::default())
                .await
                .unwrap()
                .demand
                .expect("the other Agent's message is offered")
                .offer
                .event_id
        } else {
            demand(&f).await.offer.event_id
        };
        assert_eq!(offered, format!("${other}"), "budget: {budget}");
        assert_eq!(
            recorded(&mut db, lost, &format!("${lost_event}")).await,
            "pending/"
        );
        // A message to it is taken in, as by an Agent without periods.
        retain(&f, lost_request, &m, &event("later")).await;
        assert_eq!(
            recorded(&mut db, lost, &format!("${}", event("later"))).await,
            "pending/"
        );
    }
}

/// An Agent whose calendar cannot be read, on a server whose time zone
/// database no longer knows the zone its calendar names. Every copy of that
/// calendar is stored as it was (its recurring terms, the pool grant its
/// reserve command carries, the commands of its processes), and each is read
/// as that server reads it. The room's status is read as ever, and a new
/// message to the Agent is taken in and waits, as for an Agent without
/// periods; a read of its run control goes ahead. Its own process can take
/// no step of its work: the work poll, a step of the work it was given and
/// the renewal of its lease are refused, so a turn under way ends with its
/// lease. A grant naming that zone is refused as ever.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn an_agent_whose_calendar_cannot_be_read_can_take_no_step_of_its_work() {
    let (f, request, assignment, m) = Box::pin(prepared_pool_calendar(true, true)).await;
    let runtime = shared_poll(&f).await;
    let grant = runtime
        .command
        .reserve_command
        .pool_grant
        .clone()
        .expect("a pool Agent");
    let zone = grant
        .calendar
        .as_ref()
        .expect("its grant carries its calendar")
        .time_zone
        .clone();
    let activity = save(&f, &runtime, "qualified", 101)
        .await
        .unwrap()
        .activity
        .unwrap();
    let message = |id: &str| crate::transport::RoutedEvent {
        event_id: id.into(),
        room_id: request.room_id.clone(),
        sender_mxid: f.outsider.p.mxid.clone(),
        body: "Work on this".into(),
        mentioned_mxids: Default::default(),
        thread_root: Some(id.into()),
        encrypted: false,
        is_edit: false,
    };
    // A message is given to its process before the calendar is lost.
    f.domain
        .route_shared_event(
            &f.policy,
            &message("$calendar_lost_work"),
            now_ms(),
            &m.gateway,
        )
        .await
        .unwrap();
    let work = f
        .domain
        .poll_shared_work(
            &f.owner.p,
            &f.policy,
            activity.authority.clone(),
            &m.gateway,
        )
        .await
        .unwrap()
        .expect("the message is given to the process");
    let room = request.room_id.clone();
    let given = agent_row(
        &f,
        &room,
        &f.outsider.p,
        "$calendar_lost_work",
        &assignment.agent_id,
    )
    .await;
    let lost = crate::recurring_quota::test_zones::forget(&zone);
    // A grant naming the zone is refused, as a new one is; the one kept is
    // read on.
    assert!(
        matches!(
            grant.validate("example.test"),
            Err(crate::Error::Invalid("invalid_resource_grant_calendar"))
        ),
        "{zone}"
    );
    grant.validate_kept("example.test").unwrap();
    assert!(
        runtime
            .command
            .reserve_command
            .validate("example.test")
            .is_err()
    );
    runtime
        .command
        .reserve_command
        .validate_kept("example.test")
        .unwrap();
    // The room's status is read as before, and a new message is taken in
    // and waits.
    assert_eq!(
        agent_row(
            &f,
            &room,
            &f.outsider.p,
            "$calendar_lost_work",
            &assignment.agent_id
        )
        .await,
        given
    );
    f.domain
        .route_shared_event(
            &f.policy,
            &message("$calendar_lost_later"),
            now_ms(),
            &m.gateway,
        )
        .await
        .unwrap();
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    assert_eq!(
        recorded(&mut db, &assignment.id, "$calendar_lost_later").await,
        "pending/"
    );
    let later = agent_row(
        &f,
        &room,
        &f.outsider.p,
        "$calendar_lost_later",
        &assignment.agent_id,
    )
    .await;
    assert_eq!(
        json!([later["state"], later["reason"], later.get("endReason")]),
        json!(["pending", null, null])
    );
    let readiness = f
        .domain
        .shared_run_control_readiness(&f.outsider.p, &f.policy, &assignment.id)
        .await
        .unwrap();
    assert_eq!(
        readiness.run_blocking_reason.as_deref(),
        Some("already_running")
    );
    let step = SharedWorkInput {
        authority: activity.authority.clone(),
        work_id: work.id.clone(),
        work_digest: allocation_digest(&work).unwrap(),
    };
    let polled = f
        .domain
        .poll_shared_work(
            &f.owner.p,
            &f.policy,
            activity.authority.clone(),
            &m.gateway,
        )
        .await
        .map(|_| ());
    let acknowledged = f
        .domain
        .acknowledge_shared_work(&f.owner.p, &f.policy, step.clone(), &m.gateway)
        .await
        .map(|_| ());
    let renewed = f
        .domain
        .renew_shared_activity(
            &f.owner.p,
            &f.policy,
            SharedActivityRenewInput {
                authority: activity.authority.clone(),
                renewal_id: "calendar_lost_renewal".into(),
            },
            &m.gateway,
        )
        .await
        .map(|_| ());
    for (step, refused) in [
        ("work poll", polled),
        ("acknowledgement", acknowledged),
        ("renewal", renewed),
    ] {
        assert!(
            matches!(
                refused,
                Err(crate::Error::Invalid("invalid_resource_grant_calendar"))
            ),
            "{step}: {refused:?}"
        );
    }
    drop(lost);
}

/// A message of the budget's queue that v2 blocked on allowance, that the
/// queue offered and that no start took, reads to its computer as ended
/// (`expired`) once it has an end that only the status works out: its room
/// binding gone, its period over, its Agent stopped (also once it runs
/// again), its reservation fenced. The queue no longer offers such a
/// message, so a start its computer saved would otherwise hold the Agent's
/// place for good. Nothing is recorded, and the chat status keeps its own
/// end.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_budget_message_the_queue_no_longer_offers_reads_as_ended_to_its_computer() {
    for case in ["room", "period", "stop", "fence"] {
        let (mut f, r, admin, a, m) = Box::pin(setup()).await;
        f.policy = f
            .policy
            .clone()
            .with_agent_budget_deltas(true)
            .with_shared_budget_execution(true);
        let event = format!("$unoffered_{case}");
        let (d, _) = qualify(&f).await;
        let stopped = attempts::stop(&f, &d, 201).await;
        let received = retain(&f, &r, &m, &event[1..]).await;
        // v2 blocks it on allowance; then a budget is applied, and the
        // budget's queue offers it.
        let v2 = demand(&f).await;
        let mut start = attempts::start(&d, &stopped);
        start.budget_observation.retained_tokens = 100;
        start.budget_observation.remaining_tokens = 0;
        f.domain
            .block_shared_demand(
                &f.owner.p,
                &v2.offer.demand_id,
                SharedDemandBlockInput {
                    demand_digest: v2.demand_digest.clone(),
                    expected_control_revision: v2.offer.control_revision,
                    reason: "budget_blocked".into(),
                    budget: Some(start.budget_observation.clone()),
                    retries: false,
                    reoffers: false,
                },
            )
            .await
            .unwrap();
        budget_tests::apply_delta(&f, &r, &admin, 25, 230).await;
        let offered = f
            .domain
            .poll_shared_budget_demand(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .demand
            .expect("the blocked message is offered");
        assert_eq!(offered.offer.event_id, event);
        let executor = async || {
            f.domain
                .recover_shared_budget_demand(
                    &f.owner.p,
                    &offered.offer.demand_id,
                    SharedDemandRecoverInput {
                        demand_digest: offered.demand_digest.clone(),
                        retries: false,
                        reoffers: false,
                    },
                )
                .await
                .unwrap()
                .state
        };
        assert_eq!(executor().await, "offered", "{case}");
        let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
        let room = work::message(&f, &r, "scope").await.room_id;
        let read = match case {
            "room" => {
                binding_left(&f, &a, &event).await;
                ["cancelled", "room_authority_changed"]
            }
            "period" => {
                // Its Agent's periods are UTC days, and the next one began.
                periods(&mut db, &a).await;
                let next = received - received.rem_euclid(86_400_000) + 86_400_000 + 60_000;
                db.batch_execute(
                    "UPDATE hagency_agent_v1.sessions SET valid_until_ms=valid_until_ms+3*86400000",
                )
                .await
                .unwrap();
                f.domain.set_management_test_clock(next).await.unwrap();
                ["expired", "event_expired"]
            }
            "stop" => {
                let revision = f
                    .domain
                    .shared_run_control(&f.outsider.p, &a.id)
                    .await
                    .unwrap()
                    .revision;
                for (command, revision, mode) in [
                    ("unoffered_stop", revision, "paused"),
                    ("unoffered_run", revision + 1, "running"),
                ] {
                    f.domain
                        .change_shared_run_control(
                            &f.outsider.p,
                            &f.policy,
                            &a.id,
                            intake_tests::change(command, revision, mode),
                            &m.gateway,
                        )
                        .await
                        .unwrap();
                }
                ["cancelled", "explicit_stop"]
            }
            "fence" => {
                db.batch_execute(&format!(
                    "ALTER TABLE hagency_agent_v1.management_shared_assignments DISABLE TRIGGER USER;\
                     UPDATE hagency_agent_v1.management_shared_assignments SET state='fenced' WHERE id='{}';\
                     ALTER TABLE hagency_agent_v1.management_shared_assignments ENABLE TRIGGER USER",
                    a.id
                ))
                .await
                .unwrap();
                ["blocked", "assignment_authority_changed"]
            }
            _ => unreachable!(),
        };
        let status = status_of(&f, &room, &f.outsider.p, &event).await;
        assert_eq!(json!([status[0], status[1]]), json!(read), "{case}");
        assert_eq!(executor().await, "expired", "{case}");
        // Nothing is recorded: the chat status keeps its end, and so does
        // what its computer reads, also once the message's 24 hours are
        // over.
        let recorded = sql_query("SELECT reason AS payload FROM hagency_agent_v1.management_shared_budget_demand_terminals WHERE demand_id=$1")
            .bind::<Text, _>(&offered.offer.demand_id)
            .load::<Payload>(&mut db)
            .await
            .unwrap();
        assert!(recorded.is_empty(), "{case}");
        let status = status_of(&f, &room, &f.outsider.p, &event).await;
        assert_eq!(json!([status[0], status[1]]), json!(read), "{case}");
        f.domain
            .set_management_test_clock(received + 86_400_000 + 3_600_000)
            .await
            .unwrap();
        assert_eq!(executor().await, "expired", "{case}: a day later");
        f.domain.reset_management_test_clock().await.unwrap();
    }
}

/// The demand poll passes over an Agent whose pool grant no longer reads its
/// period as the time zone database built into the server reads its
/// calendar, although that database knows its zone: here the rules of its
/// zone changed, so its periods now begin elsewhere. Its start would be
/// refused (`invalid_resource_grant_calendar`), so nothing is offered for it,
/// with a warning, and the poll of its computer goes on; a message to it is
/// taken in and waits. Once the calendar reads the period again, the message
/// is offered.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn the_demand_poll_passes_over_an_agent_whose_grant_period_reads_otherwise() {
    use crate::recurring_quota::{Cadence, Calendar};
    let (f, request, assignment, m) = Box::pin(prepared_pool_calendar(true, true)).await;
    let runtime = shared_poll(&f).await;
    let grant = runtime
        .command
        .reserve_command
        .pool_grant
        .clone()
        .expect("a pool Agent");
    let zone = grant
        .calendar
        .as_ref()
        .expect("its grant carries its calendar")
        .time_zone
        .clone();
    save(&f, &runtime, "qualified", 101).await.unwrap();
    attempts::stop(&f, &runtime, 102).await;
    // The zone's rules become those of a zone whose day is still the
    // grant's (so that its reservation stands), but begins at another time,
    // for some minutes yet: the grant's period no longer reads as stored.
    let now = u64::try_from(now_ms()).unwrap();
    let rules = [
        "America/Denver",
        "Pacific/Honolulu",
        "Europe/Paris",
        "Atlantic/Azores",
    ]
    .into_iter()
    .find(|rules| {
        let period = Calendar {
            cadence: Cadence::Daily,
            time_zone: (*rules).into(),
        }
        .period_at(now)
        .unwrap();
        period.key == grant.period_key
            && i64::try_from(period.start_ms).ok() != Some(grant.period_start_ms)
            && period.end_ms > now + 300_000
    })
    .expect("a zone whose day is the grant's");
    let changed = crate::recurring_quota::test_zones::read_as(&zone, rules);
    assert!(
        matches!(
            grant.validate("example.test"),
            Err(crate::Error::Invalid("invalid_resource_grant_calendar"))
        ),
        "{zone} read as {rules}"
    );
    grant.validate_kept("example.test").unwrap();
    let event = crate::transport::RoutedEvent {
        event_id: "$rules_changed".into(),
        room_id: request.room_id.clone(),
        sender_mxid: f.outsider.p.mxid.clone(),
        body: "Work on this".into(),
        mentioned_mxids: Default::default(),
        thread_root: Some("$rules_changed".into()),
        encrypted: false,
        is_edit: false,
    };
    f.domain
        .route_shared_event(&f.policy, &event, now_ms(), &m.gateway)
        .await
        .unwrap();
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    let poll = async || {
        f.domain
            .poll_shared_demand(&f.owner.p, &f.policy, SharedDemandPollInput::default())
            .await
            .unwrap()
            .demand
            .map(|d| d.offer.event_id)
    };
    assert_eq!(poll().await, None, "nothing that cannot start is offered");
    assert_eq!(
        recorded(&mut db, &assignment.id, "$rules_changed").await,
        "pending/",
        "the message waits"
    );
    drop(changed);
    assert_eq!(poll().await.as_deref(), Some("$rules_changed"));
}

/// An Agent whose calendar cannot be read holds back no poll of its
/// computer. Its fence takes authority away and is delivered as it was
/// issued, without the calendar of its pool grant; so is its stopped
/// process, for cleanup, and its stop's receipt is recorded. A command that
/// would grant authority under that calendar (here a second Agent's
/// reservation, from the same pool) is passed over, with a warning, and the
/// commands of the computer's other Agents are delivered.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn an_agent_whose_calendar_cannot_be_read_holds_back_no_poll_of_its_computer() {
    use crate::management_pool_types::DecidePoolAgent;
    use crate::management_tests::allocations::pool_agents;
    #[derive(QueryableByName)]
    struct Command {
        #[diesel(sql_type = Text)]
        id: String,
    }
    let (f, request, _assignment, _m, parts) =
        Box::pin(prepared_pool_parts(true, true, None, false)).await;
    let (pool, _) = parts.expect("a pool with periods");
    let runtime = shared_poll(&f).await;
    let zone = runtime
        .command
        .reserve_command
        .pool_grant
        .as_ref()
        .and_then(|g| g.calendar.as_ref())
        .expect("its grant carries its calendar")
        .time_zone
        .clone();
    save(&f, &runtime, "qualified", 101).await.unwrap();
    let decide = |id: &str| DecidePoolAgent {
        command_id: format!("{id}_approve"),
        expected_revision: 1,
        decision: crate::management_types::Decision::Approve,
    };
    // A second Agent of the same pool, and an Agent of another pool without
    // periods, wait for their reservations on the same computer.
    let mut input = pool_agents::input(&pool, "same_pool");
    input.renewal_mode = Some(crate::recurring_quota::RenewalMode::Automatic);
    let same = f
        .domain
        .request_pool_agent(&f.outsider.p, &f.policy, &pool.contribution.id, input)
        .await
        .unwrap();
    f.domain
        .decide_pool_agent(&f.owner.p, &f.policy, &same.id, decide("same_pool"))
        .await
        .unwrap();
    let other = f
        .domain
        .create_contribution(
            &f.owner.p,
            &f.policy,
            crate::management_tests::offer(&f, "other_capacity"),
        )
        .await
        .unwrap();
    let other = f
        .domain
        .decide_management_request(
            &f.admin.p,
            &f.policy,
            &other.request.id,
            crate::management_tests::approve("admit_other_capacity", 1),
        )
        .await
        .unwrap();
    let mut grant =
        crate::management_tests::allocations::grant_input(&f, &other, &f.outsider.p).await;
    grant.command_id = "publish_other_grant".into();
    grant.receipt.version = 2;
    grant.receipt.admission_request_id = Some(other.request.id.clone());
    f.domain
        .publish_management_grant(&f.owner.p, &f.policy, &other.contribution.id, grant)
        .await
        .unwrap();
    let second = f
        .domain
        .request_pool_agent(
            &f.outsider.p,
            &f.policy,
            &other.contribution.id,
            pool_agents::input(&other, "other_pool"),
        )
        .await
        .unwrap();
    f.domain
        .decide_pool_agent(&f.owner.p, &f.policy, &second.id, decide("other_pool"))
        .await
        .unwrap();
    // The first Agent is stopped for good, and its zone is then no longer
    // known.
    let current = f
        .domain
        .pool_agent_request(&f.owner.p, &request.id)
        .await
        .unwrap();
    f.domain
        .stop_pool_agent(
            &f.owner.p,
            &request.id,
            RevokeInput {
                command_id: "stop_lost_calendar".into(),
                expected_revision: current.revision,
            },
        )
        .await
        .unwrap();
    let lost = crate::recurring_quota::test_zones::forget(&zone);
    let fence = poll(&f).await;
    let AgentExecutorCommand::Fence(c) = &fence.command else {
        panic!("its fence comes first")
    };
    assert_eq!(c.reserve_command.request_id, request.id);
    // The reservation the lost calendar would grant is passed over, wherever
    // the computer's cursor stands.
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    let mut reserve = async |request: &str| {
        sql_query("SELECT w.id FROM hagency_agent_v1.management_agent_executor_commands w JOIN hagency_agent_v1.management_agent_intents i ON i.id=w.intent_id WHERE i.request_id=$1 AND w.operation='agent.reserve'")
            .bind::<Text, _>(request)
            .get_result::<Command>(&mut db)
            .await
            .unwrap()
            .id
    };
    let (blocked, served) = (reserve(&same.id).await, reserve(&second.id).await);
    let d = f
        .domain
        .poll_managed_agent_executor(
            &f.owner.p,
            &f.policy,
            ExecutorPollInput {
                after: (served < blocked).then_some(served),
            },
        )
        .await
        .unwrap()
        .expect("the other Agent's reservation is delivered");
    let AgentExecutorCommand::Reserve(c) = &d.command else {
        panic!("a reservation")
    };
    assert_eq!(c.request_id, second.id);
    // Its process is delivered for cleanup, and its stop is recorded.
    let cleanup = f
        .domain
        .poll_shared_runtime(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .expect("its process is delivered");
    assert_eq!(cleanup.command.command_id, runtime.command.command_id);
    assert!(cleanup.cleanup_allowed && !cleanup.execution_allowed);
    attempts::stop(&f, &runtime, 102).await;
    drop(lost);
}

/// Nor does such an Agent hold back the Matrix poll of its computer, the
/// issuance of first processes or the attempt poll. Here the zone of a pool
/// is no longer known while an attempt of its first Agent is qualified, and
/// while a second Agent of that pool waits for its room membership to be
/// checked and, later, for its first process. An Agent of another pool on
/// the same computer waits for each of these too. Each poll passes over what
/// it cannot read, with a warning, and serves the other pool's Agent. Once
/// the time bound has stopped the qualified attempt, its cleanup is
/// delivered and its stop's receipt recorded.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn an_agent_whose_calendar_cannot_be_read_holds_back_no_matrix_or_attempt_poll() {
    use crate::management_pool_types::DecidePoolAgent;
    use crate::management_shared_attempt_types::UNCERTAIN_TIMEOUT;
    use crate::management_tests::allocations::pool_agents;
    let (f, _request, _assignment, m, parts) =
        Box::pin(prepared_pool_parts(false, true, None, false)).await;
    let (pool, _) = parts.expect("a pool with periods");
    // The first Agent's process stops, and an attempt of it is qualified.
    let runtime = shared_poll(&f).await;
    let zone = runtime
        .command
        .reserve_command
        .pool_grant
        .as_ref()
        .and_then(|g| g.calendar.as_ref())
        .expect("its grant carries its calendar")
        .time_zone
        .clone();
    save(&f, &runtime, "qualified", 101).await.unwrap();
    let stopped = attempts::stop(&f, &runtime, 102).await;
    let attempt = f
        .domain
        .start_shared_attempt(
            &f.owner.p,
            &f.policy,
            attempts::start(&runtime, &stopped),
            &m.gateway,
        )
        .await
        .unwrap();
    let activity = f
        .domain
        .record_shared_attempt_process(
            &f.owner.p,
            &f.policy,
            &attempt.command.command_id,
            attempts::result(&attempt, "qualified", 110),
        )
        .await
        .unwrap()
        .activity
        .expect("its activity lease");
    // It is no longer reported on: its window and its activity lease end.
    wait_until(
        &f,
        attempt.command.expires_at_ms.max(activity.expires_at_ms),
    )
    .await;
    // A second Agent of the same pool, then an Agent of another pool, are
    // reserved on the same computer.
    let decide = |id: &str| DecidePoolAgent {
        command_id: format!("{id}_approve"),
        expected_revision: 1,
        decision: crate::management_types::Decision::Approve,
    };
    // Each receipt of the computer reads a later ledger revision.
    let reserve = async |request: &str, revision: i64| {
        let d = poll(&f).await;
        let AgentExecutorCommand::Reserve(c) = &d.command else {
            panic!("a reservation")
        };
        assert_eq!(c.request_id, request);
        let mut v = reservation(&d);
        if let AgentExecutorReceipt::Reserve(r) = &mut v.receipt {
            r.ledger_revision = revision;
        }
        f.domain
            .record_managed_agent_executor_result(&f.owner.p, &f.policy, id(&d), v)
            .await
            .unwrap()
            .assignment
            .unwrap()
    };
    let mut input = pool_agents::input(&pool, "same_pool");
    input.renewal_mode = Some(crate::recurring_quota::RenewalMode::Automatic);
    let same = f
        .domain
        .request_pool_agent(&f.outsider.p, &f.policy, &pool.contribution.id, input)
        .await
        .unwrap();
    f.domain
        .decide_pool_agent(&f.owner.p, &f.policy, &same.id, decide("same_pool"))
        .await
        .unwrap();
    let same_assignment = reserve(&same.id, 130).await;
    let other = f
        .domain
        .create_contribution(
            &f.owner.p,
            &f.policy,
            crate::management_tests::offer(&f, "other_capacity"),
        )
        .await
        .unwrap();
    let other = f
        .domain
        .decide_management_request(
            &f.admin.p,
            &f.policy,
            &other.request.id,
            crate::management_tests::approve("admit_other_capacity", 1),
        )
        .await
        .unwrap();
    let mut grant =
        crate::management_tests::allocations::grant_input(&f, &other, &f.outsider.p).await;
    grant.command_id = "publish_other_grant".into();
    grant.receipt.version = 2;
    grant.receipt.admission_request_id = Some(other.request.id.clone());
    f.domain
        .publish_management_grant(&f.owner.p, &f.policy, &other.contribution.id, grant)
        .await
        .unwrap();
    let second = f
        .domain
        .request_pool_agent(
            &f.outsider.p,
            &f.policy,
            &other.contribution.id,
            pool_agents::input(&other, "other_pool"),
        )
        .await
        .unwrap();
    f.domain
        .decide_pool_agent(&f.owner.p, &f.policy, &second.id, decide("other_pool"))
        .await
        .unwrap();
    let second_assignment = reserve(&second.id, 140).await;
    // Their rooms, as the first Agent's was before its membership was
    // verified.
    let events = || {
        vec![
            json!({"type":"m.room.create","state_key":"","content":{}}),
            json!({"type":"m.room.join_rules","state_key":"","content":{"join_rule":"invite"}}),
            json!({"type":"m.room.history_visibility","state_key":"","content":{"history_visibility":"joined"}}),
            json!({"type":"m.room.guest_access","state_key":"","content":{"guest_access":"forbidden"}}),
            json!({"type":"m.room.member","state_key":f.outsider.p.mxid,"content":{"membership":"join"}}),
            json!({"type":"m.room.member","state_key":SERVICE,"content":{"membership":"invite"}}),
        ]
    };
    let rooms = matrix_fixture_from_states(HashMap::from([
        (same.room_id.clone(), events()),
        (second.room_id.clone(), events()),
    ]))
    .await;
    let verify = async |a: &PendingManagedAssignment, request: &str, revision: i64| {
        let d = f
            .domain
            .poll_managed_agent_matrix(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .expect("a Matrix check is delivered");
        assert_eq!(d.command.assignment_id, a.id);
        let observation = ManagedAgentMatrixObservation {
            version: 1,
            command_id: d.command.command_id.clone(),
            command_digest: d.command_digest.clone(),
            assignment_id: a.id.clone(),
            agent_reservation_id: a.agent_reservation_id.clone(),
            reserve_command_digest: d.command.reserve_command_digest.clone(),
            reserve_receipt_digest: a.reserve_receipt_digest.clone(),
            observed_ledger_revision: revision,
            eligible: true,
            reason: None,
            valid_until_ms: d.command.expires_at_ms,
        };
        f.domain
            .record_managed_agent_matrix(
                &f.owner.p,
                &f.policy,
                &d.command.command_id,
                AgentMatrixResultInput {
                    command_digest: d.command_digest,
                    token: d.token,
                    observation,
                },
            )
            .await
            .unwrap();
        f.domain
            .reconcile_managed_agent_matrix(&a.id, &rooms.gateway, &rooms.matrix, Some(&f.policy))
            .await
            .unwrap();
        let membership = f
            .domain
            .managed_agent_matrix(&f.outsider.p, &f.policy, request)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(membership.state, "matrix_verified");
    };
    // The pool's zone is no longer known. The Matrix poll passes over the
    // second Agent of that pool, which comes first, and checks the other
    // pool's Agent.
    assert!(same_assignment.id < second_assignment.id);
    let lost = crate::recurring_quota::test_zones::forget(&zone);
    verify(&second_assignment, &second.id, 150).await;
    // Known again, it checks that Agent too; known no longer, the runtime
    // poll issues no first process for it, and issues the other's.
    drop(lost);
    verify(&same_assignment, &same.id, 160).await;
    let lost = crate::recurring_quota::test_zones::forget(&zone);
    let issued = shared_poll(&f).await;
    assert_eq!(issued.command.assignment_id, second_assignment.id);
    // The other Agent's process stops, and an attempt of it starts. The
    // attempt poll passes over the first Agent's attempt, which comes first,
    // and delivers the other Agent's.
    save(&f, &issued, "qualified", 301).await.unwrap();
    let second_stopped = attempts::stop(&f, &issued, 302).await;
    let second_attempt = f
        .domain
        .start_shared_attempt(
            &f.owner.p,
            &f.policy,
            attempts::start(&issued, &second_stopped),
            &rooms.gateway,
        )
        .await
        .unwrap();
    assert!(attempt.command.command_id < second_attempt.command.command_id);
    let attempt_poll = async || {
        f.domain
            .poll_shared_attempt(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .expect("an attempt is delivered")
    };
    let served = attempt_poll().await;
    assert_eq!(served.command.command_id, second_attempt.command.command_id);
    assert!(served.execution_allowed);
    // Once the time bound has stopped it, its cleanup is delivered, and its
    // stop's receipt is recorded.
    let bound = attempt.command.expires_at_ms.max(activity.expires_at_ms) + 30_000 + 180_000;
    f.domain
        .set_management_test_clock(bound + 1000)
        .await
        .unwrap();
    let cleanup = attempt_poll().await;
    assert_eq!(cleanup.command.command_id, attempt.command.command_id);
    assert!(cleanup.cleanup_allowed && !cleanup.execution_allowed);
    let mut receipt = attempts::result(&cleanup, "stopped", 320);
    receipt.receipt.reason = Some(UNCERTAIN_TIMEOUT.into());
    let ack = f
        .domain
        .record_shared_attempt_process(&f.owner.p, &f.policy, &attempt.command.command_id, receipt)
        .await
        .unwrap();
    assert_eq!(ack.state, "stopped");
    f.domain.reset_management_test_clock().await.unwrap();
    drop(lost);
}
