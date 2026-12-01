//! ADR-193 amendment: an event whose attempt provably never started runs again
//! in place, at most three times, and only on the executor's own evidence.
use super::*;
#[path = "management_shared_status_tests.rs"]
mod status_tests;

async fn retry(
    f: &Fixture,
    o: &SharedDemandStatus,
    attempt: &SharedAttemptDelivery,
    n: i64,
    result: SharedAttemptResultInput,
) -> crate::Result<SharedDemandRetryReply> {
    f.domain
        .retry_shared_demand(
            &f.owner.p,
            &f.policy,
            &o.offer.demand_id,
            SharedDemandRetryInput {
                demand_digest: o.demand_digest.clone(),
                expected_control_revision: o.offer.control_revision,
                retry: n,
                attempt_id: attempt.command.command_id.clone(),
                result,
            },
        )
        .await
}
// Issue with the attempt window already over in real time: its tickets lapse
// at once, so a cleanup ticket needs no 30 s wait. Only for attempts that
// are meant to end not_started.
async fn start_lapsed(
    f: &Fixture,
    m: &MatrixFixture,
    o: &SharedDemandStatus,
    input: SharedDemandStartInput,
) -> SharedAttemptDelivery {
    f.domain
        .set_management_test_clock(db_now(f).await - 31_000)
        .await
        .unwrap();
    let issued = f
        .domain
        .start_shared_demand(&f.owner.p, &f.policy, &o.offer.demand_id, input, &m.gateway)
        .await;
    f.domain.reset_management_test_clock().await.unwrap();
    let issued = issued.unwrap();
    assert!(issued.execution_allowed);
    issued
}
// The executor never claimed `issued`: its cleanup ticket and not_started evidence.
async fn unstarted(
    f: &Fixture,
    issued: &SharedAttemptDelivery,
    ledger: i64,
) -> SharedAttemptResultInput {
    let cleanup = attempt_poll(f).await;
    assert_eq!(cleanup.command.command_id, issued.command.command_id);
    assert!(cleanup.cleanup_allowed && !cleanup.execution_allowed);
    let mut v = attempts::result(issued, "not_started", ledger);
    v.receipt.process_digest = None;
    v.token = cleanup.token;
    v
}
fn retried(
    o: &SharedDemandStatus,
    previous: &SharedAttemptDelivery,
    stop: &str,
    observed: i64,
    n: i64,
) -> SharedDemandStartInput {
    let mut input = after(o, previous, stop, "", observed);
    input.start.start_intent_id = format!("sdr{n}_{}", o.offer.demand_id);
    input.retry = Some(n);
    input
}
// The same start, from an executor that takes messages back.
fn reoffering(mut input: SharedDemandStartInput) -> SharedDemandStartInput {
    input.reoffers = true;
    input
}
async fn work_items(f: &Fixture, event: &str) -> i64 {
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("SELECT count(*)::bigint AS count FROM hagency_agent_v1.management_shared_work WHERE event_id=$1")
        .bind::<Text, _>(event)
        .get_result::<Count>(&mut db)
        .await
        .unwrap()
        .count
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_not_started_retries_same_event_once_in_place() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "retry_lost").await;
    retain(&f, &r, &m, "retry_next").await;
    let lost = demand(&f).await;
    assert_eq!(lost.offer.event_id, "$retry_lost");
    let issued = start_lapsed(&f, &m, &lost, start_input(&lost, &d, &stopped)).await;
    let evidence = unstarted(&f, &issued, 210).await;
    // Out of order or for another attempt: refused, nothing recorded.
    assert!(conflict(
        retry(&f, &lost, &issued, 2, evidence.clone()).await,
        "shared_demand_retry_changed"
    ));
    let reply = retry(&f, &lost, &issued, 1, evidence.clone())
        .await
        .unwrap();
    assert_eq!(reply.acknowledgement.state, "stopped");
    assert_eq!(
        (reply.demand.state.as_str(), reply.demand.retry),
        ("retry_offered", Some(1))
    );
    // A lost reply is replayed exactly.
    let again = retry(&f, &lost, &issued, 1, evidence).await.unwrap();
    assert_eq!(
        again.acknowledgement.receipt_digest,
        reply.acknowledgement.receipt_digest
    );
    assert_eq!(again.demand.state, "retry_offered");
    // The retried event keeps its FIFO place: the next event is not offered.
    let offered = next_offer(&f).await;
    assert_eq!(offered.offer.demand_id, lost.offer.demand_id);
    assert_eq!(offered.state, "retry_offered");
    let mut original = start_input(&lost, &d, &stopped);
    original.start.start_intent_id = "replayed_original".into();
    assert!(
        f.domain
            .start_shared_demand(
                &f.owner.p,
                &f.policy,
                &lost.offer.demand_id,
                original,
                &m.gateway
            )
            .await
            .is_err(),
        "the original start never runs again"
    );
    let input = retried(
        &offered,
        &issued,
        &reply.acknowledgement.receipt_digest,
        211,
        1,
    );
    let started = f
        .domain
        .start_shared_demand(
            &f.owner.p,
            &f.policy,
            &lost.offer.demand_id,
            input.clone(),
            &m.gateway,
        )
        .await
        .unwrap();
    assert!(started.execution_allowed);
    assert_eq!(
        started.command.process_attempt,
        issued.command.process_attempt + 1
    );
    assert!(started.command.predecessor.process_digest.is_empty());
    assert_eq!(
        started.command.predecessor.stopped_receipt_digest,
        reply.acknowledgement.receipt_digest
    );
    // A lost start reply never starts a second attempt.
    let replayed = f
        .domain
        .start_shared_demand(
            &f.owner.p,
            &f.policy,
            &lost.offer.demand_id,
            input,
            &m.gateway,
        )
        .await
        .unwrap();
    assert_eq!(replayed.command.command_id, started.command.command_id);
    assert!(!replayed.execution_allowed);
    assert_eq!(recovered(&f, &lost).await.retry, Some(1));
    let activity = record(&f, &started, attempts::result(&started, "qualified", 220))
        .await
        .unwrap()
        .activity
        .unwrap();
    let w = f
        .domain
        .poll_shared_work(&f.owner.p, &f.policy, activity.authority, &m.gateway)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(w.event_id, "$retry_lost", "the same event runs");
    assert_eq!(work_items(&f, "$retry_lost").await, 1, "exactly once");
    let bound = recovered(&f, &lost).await;
    assert_eq!(bound.state, "bound");
    assert_eq!(
        bound.binding.unwrap().runtime_command_id,
        started.command.command_id
    );
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_time_bound_never_replays_but_later_not_started_retries_once() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "late_lost").await;
    retain(&f, &r, &m, "late_next").await;
    let lost = demand(&f).await;
    // Start accepted, reply lost, executor away past the time bound.
    let issued = start_lapsed(&f, &m, &lost, start_input(&lost, &d, &stopped)).await;
    f.domain
        .set_management_test_clock(issued.command.expires_at_ms + 30_000 + 180_000 + 1_000)
        .await
        .unwrap();
    for _ in 0..64 {
        if runtime_state(&f, &issued.command.command_id).await.0 == "stopped" {
            break;
        }
        let _ = f.domain.sweep_shared_attempt_timeouts().await;
    }
    assert_eq!(
        runtime_state(&f, &issued.command.command_id).await,
        ("stopped".into(), true)
    );
    // The server's own bound neither replays nor ends the event at once: it
    // waits for the executor's evidence, a bounded time, and holds the FIFO
    // place.
    let held = recovered(&f, &lost).await;
    assert_eq!((held.state.as_str(), held.retry), ("start_committed", None));
    assert_eq!(next_offer(&f).await.offer.demand_id, lost.offer.demand_id);
    assert_eq!(work_items(&f, "$late_lost").await, 0);
    // The executor returns and proves it never claimed the attempt.
    let evidence = unstarted(&f, &issued, 210).await;
    let reply = retry(&f, &lost, &issued, 1, evidence).await.unwrap();
    assert_eq!(reply.demand.state, "retry_offered");
    let started = f
        .domain
        .start_shared_demand(
            &f.owner.p,
            &f.policy,
            &lost.offer.demand_id,
            retried(
                &reply.demand,
                &issued,
                &reply.acknowledgement.receipt_digest,
                211,
                1,
            ),
            &m.gateway,
        )
        .await
        .unwrap();
    let activity = record(&f, &started, attempts::result(&started, "qualified", 220))
        .await
        .unwrap()
        .activity
        .unwrap();
    let w = f
        .domain
        .poll_shared_work(&f.owner.p, &f.policy, activity.authority, &m.gateway)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(w.event_id, "$late_lost");
    assert_eq!(work_items(&f, "$late_lost").await, 1);
    // Work that was given to a process is never ended by that wait's bound.
    f.domain
        .set_management_test_clock(retry_asked(&f, &lost).await + 180_000 + 1_000)
        .await
        .unwrap();
    f.domain.sweep_shared_attempt_timeouts().await.unwrap();
    assert_eq!(recovered(&f, &lost).await.state, "bound");
    assert_eq!(work_items(&f, "$late_lost").await, 1);
    f.domain.reset_management_test_clock().await.unwrap();
}

/// When the executor first asked to retry `o`'s event.
async fn retry_asked(f: &Fixture, o: &SharedDemandStatus) -> i64 {
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("SELECT created_at_ms AS count FROM hagency_agent_v1.management_shared_demand_retries WHERE demand_id=$1 AND retry=1")
        .bind::<Text, _>(&o.offer.demand_id)
        .get_result::<Count>(&mut db)
        .await
        .unwrap()
        .count
}

/// The executor declares its protocol on each request, for five minutes by
/// the real clock. This test clock runs further ahead than that: the
/// declaration lasts until `at`, as later requests would keep it.
async fn declared_until(f: &Fixture, at: i64) {
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("UPDATE hagency_agent_v1.management_shared_executor_protocols SET expires_at_ms=$2 WHERE owner_user_id=$1 AND expires_at_ms<$2")
        .bind::<Text, _>(&f.owner.p.user_id)
        .bind::<BigInt, _>(at)
        .execute(&mut db)
        .await
        .unwrap();
}

/// The state of `o`'s intake, read without any call that could change it.
async fn intake_state(f: &Fixture, o: &SharedDemandStatus) -> String {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type=Text)]
        state: String,
    }
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("SELECT q.state FROM hagency_agent_v1.management_shared_intake q JOIN hagency_agent_v1.management_shared_demands d ON d.intake_id=q.id WHERE d.id=$1")
        .bind::<Text, _>(&o.offer.demand_id)
        .get_result::<Row>(&mut db)
        .await
        .unwrap()
        .state
}

/// An attempt that never reported a process, whose executor does not come
/// back, holds its message and the queue behind it a bounded time, once:
/// three minutes past the attempt's own time bound, or past the executor's
/// first request to retry the event if that came later. Then the message
/// ends as never started without any poll, its sender may send it again,
/// and the next message is offered. Nothing of it ever runs.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_unreported_attempt_waits_a_bounded_time_once() {
    for asks in [false, true] {
        let (f, r, _admin, _a, m) = Box::pin(setup()).await;
        // Event ids are unique in the database: one pair for each run.
        let (lost_id, next_id) = (format!("away_lost_{asks}"), format!("away_next_{asks}"));
        let (lost_event, next_event) = (format!("${lost_id}"), format!("${next_id}"));
        let (d, _) = qualify(&f).await;
        let stopped = attempts::stop(&f, &d, 201).await;
        retain(&f, &r, &m, &lost_id).await;
        retain(&f, &r, &m, &next_id).await;
        let lost = demand(&f).await;
        let issued = start_lapsed(&f, &m, &lost, start_input(&lost, &d, &stopped)).await;
        declared_until(&f, issued.command.expires_at_ms + 3_600_000).await;
        // Never claimed: its last evidence is the end of its window, and the
        // time bound stops it three minutes later.
        let stopped_at = issued.command.expires_at_ms + 180_000;
        f.domain
            .set_management_test_clock(stopped_at)
            .await
            .unwrap();
        for _ in 0..64 {
            if runtime_state(&f, &issued.command.command_id).await.0 == "stopped" {
                break;
            }
            let _ = f.domain.sweep_shared_attempt_timeouts().await;
        }
        assert_eq!(
            runtime_state(&f, &issued.command.command_id).await,
            ("stopped".into(), true)
        );
        // Up to the end of its wait, neither the sweep nor a poll ends it.
        let mut bound = stopped_at + 180_000;
        f.domain.set_management_test_clock(bound - 1).await.unwrap();
        f.domain.sweep_shared_attempt_timeouts().await.unwrap();
        assert_eq!(next_offer(&f).await.offer.demand_id, lost.offer.demand_id);
        assert_eq!(recovered(&f, &lost).await.state, "start_committed");
        let receipt = if asks {
            // The executor comes back just in time and asks for a retry,
            // which it then never starts: the wait is bounded from that
            // request, and only from the first one.
            let evidence = unstarted(&f, &issued, 210).await;
            let reply = retry(&f, &lost, &issued, 1, evidence).await.unwrap();
            assert_eq!(reply.demand.state, "retry_offered");
            bound = retry_asked(&f, &lost).await + 180_000;
            assert!(bound > stopped_at + 180_000);
            f.domain.set_management_test_clock(bound - 1).await.unwrap();
            f.domain.sweep_shared_attempt_timeouts().await.unwrap();
            assert_eq!(recovered(&f, &lost).await.state, "retry_offered");
            reply.acknowledgement.receipt_digest
        } else {
            String::new()
        };
        // The operations guide counts it as a message that still waits for
        // its executor, until its wait ends.
        assert_eq!(guide_counts(&f, &lost.offer.demand_id).await, 1);
        // At its end the sweep ends it, with no poll.
        f.domain.set_management_test_clock(bound).await.unwrap();
        f.domain.sweep_shared_attempt_timeouts().await.unwrap();
        assert_eq!(intake_state(&f, &lost).await, "blocked", "asks={asks}");
        assert_eq!(guide_counts(&f, &lost.offer.demand_id).await, 0);
        assert_eq!(recovered(&f, &lost).await.state, "head_changed");
        assert_eq!(work_items(&f, &lost_event).await, 0);
        let room = work::message(&f, &r, "scope").await.room_id;
        for (reader, again) in [(&f.outsider.p, true), (&f.owner.p, false)] {
            assert_eq!(
                status_of(&f, &room, reader, &lost_event).await,
                json!(["blocked", "head_changed", "never_started", again])
            );
        }
        // The executor's evidence, given late, ends the process for the
        // chain; the event is not retried, and the next one runs on top.
        let receipt = if asks {
            receipt
        } else {
            let evidence = unstarted(&f, &issued, 210).await;
            let ack = record(&f, &issued, evidence).await.unwrap();
            assert_eq!(recovered(&f, &lost).await.state, "head_changed");
            ack.receipt_digest
        };
        let next = next_offer(&f).await;
        assert_eq!(next.offer.event_id, next_event);
        assert_eq!(next.offer.predecessor_command_id, issued.command.command_id);
        let started = f
            .domain
            .start_shared_demand(
                &f.owner.p,
                &f.policy,
                &next.offer.demand_id,
                after(&next, &issued, &receipt, "", 220),
                &m.gateway,
            )
            .await
            .unwrap();
        let activity = record(&f, &started, attempts::result(&started, "qualified", 221))
            .await
            .unwrap()
            .activity
            .unwrap();
        let w = f
            .domain
            .poll_shared_work(&f.owner.p, &f.policy, activity.authority, &m.gateway)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(w.event_id, next_event, "the ended event is never replayed");
        assert_eq!(work_items(&f, &lost_event).await, 0);
        f.domain.reset_management_test_clock().await.unwrap();
    }
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_unknowable_attempt_stays_terminal_and_is_never_retried() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "unknown_lost").await;
    retain(&f, &r, &m, "unknown_next").await;
    let lost = demand(&f).await;
    // A start that does not say its executor takes messages back.
    let issued = start_lapsed(&f, &m, &lost, start_input(&lost, &d, &stopped)).await;
    // Claimed: the executor reported a process before going silent.
    f.domain
        .set_management_test_clock(issued.command.issued_at_ms + 1_000)
        .await
        .unwrap();
    record(&f, &issued, attempts::result(&issued, "qualified", 210))
        .await
        .unwrap();
    f.domain
        .set_management_test_clock(issued.command.expires_at_ms + 30_000 + 180_000 + 1_000)
        .await
        .unwrap();
    for _ in 0..64 {
        if runtime_state(&f, &issued.command.command_id).await.0 == "stopped" {
            break;
        }
        let _ = f.domain.sweep_shared_attempt_timeouts().await;
    }
    assert_eq!(recovered(&f, &lost).await.state, "head_changed");
    let cleanup = attempt_poll(&f).await;
    assert_eq!(cleanup.command.command_id, issued.command.command_id);
    let mut forged = attempts::result(&issued, "not_started", 211);
    forged.receipt.process_digest = None;
    forged.token = cleanup.token.clone();
    assert!(
        conflict(
            retry(&f, &lost, &issued, 1, forged).await,
            "shared_attempt_not_unstarted"
        ),
        "a process that may have run is never retried"
    );
    // Nor on its stop: the start did not say that its executor takes
    // messages back.
    let mut evidence = attempts::result(&issued, "stopped", 212);
    evidence.receipt.reason = Some(UNCERTAIN_TIMEOUT.into());
    evidence.token = cleanup.token;
    assert!(matches!(
        retry(&f, &lost, &issued, 1, evidence).await,
        Err(crate::Error::Invalid("invalid_shared_demand_retry"))
    ));
    let held = recovered(&f, &lost).await;
    assert_eq!((held.state.as_str(), held.retry), ("head_changed", None));
    let input = retried(&held, &issued, &"0".repeat(64), 212, 1);
    assert!(
        f.domain
            .start_shared_demand(
                &f.owner.p,
                &f.policy,
                &lost.offer.demand_id,
                input,
                &m.gateway
            )
            .await
            .is_err()
    );
    assert_eq!(work_items(&f, "$unknown_lost").await, 0, "never replayed");
    f.domain.reset_management_test_clock().await.unwrap();
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_silent_claimed_attempt_waits_for_its_stop_and_takes_no_forged_one() {
    for asks in [false, true] {
        let (f, r, _admin, _a, m) = Box::pin(setup()).await;
        let (d, _) = qualify(&f).await;
        let stopped = attempts::stop(&f, &d, 201).await;
        retain(&f, &r, &m, &format!("unknown_lost_{asks}")).await;
        retain(&f, &r, &m, &format!("unknown_next_{asks}")).await;
        let lost = demand(&f).await;
        // Its executor takes messages back.
        let input = reoffering(start_input(&lost, &d, &stopped));
        let issued = start_lapsed(&f, &m, &lost, input).await;
        // Claimed: the executor reported a process before going silent. It
        // was never given the event.
        f.domain
            .set_management_test_clock(issued.command.issued_at_ms + 1_000)
            .await
            .unwrap();
        record(&f, &issued, attempts::result(&issued, "qualified", 210))
            .await
            .unwrap();
        f.domain
            .set_management_test_clock(issued.command.expires_at_ms + 30_000 + 180_000 + 1_000)
            .await
            .unwrap();
        for _ in 0..64 {
            if runtime_state(&f, &issued.command.command_id).await.0 == "stopped" {
                break;
            }
            let _ = f.domain.sweep_shared_attempt_timeouts().await;
        }
        // The time bound retries nothing and ends nothing: the event waits
        // for the executor's evidence that the process stopped.
        let waiting = recovered(&f, &lost).await;
        assert_eq!(
            (waiting.state.as_str(), waiting.retry),
            ("start_committed", None)
        );
        let cleanup = attempt_poll(&f).await;
        assert_eq!(cleanup.command.command_id, issued.command.command_id);
        let mut forged = attempts::result(&issued, "not_started", 211);
        forged.receipt.process_digest = None;
        forged.token = cleanup.token.clone();
        assert!(
            conflict(
                retry(&f, &lost, &issued, 1, forged).await,
                "shared_attempt_not_unstarted"
            ),
            "a process that reported is never called unstarted"
        );
        let mut evidence = attempts::result(&issued, "stopped", 212);
        evidence.receipt.reason = Some(UNCERTAIN_TIMEOUT.into());
        evidence.token = cleanup.token;
        if asks {
            // No turn began for the event in that process: the server never
            // gave it the event. The executor asks, and the event runs again.
            let reply = retry(&f, &lost, &issued, 1, evidence).await.unwrap();
            assert_eq!(
                (reply.demand.state.as_str(), reply.demand.retry),
                ("retry_offered", Some(1))
            );
            assert_eq!(
                next_offer(&f).await.offer.event_id,
                format!("$unknown_lost_{asks}")
            );
            f.domain.reset_management_test_clock().await.unwrap();
            continue;
        }
        // An executor that only reports the stop ends the event, as before.
        record(&f, &issued, evidence).await.unwrap();
        assert_eq!(
            next_offer(&f).await.offer.event_id,
            format!("$unknown_next_{asks}")
        );
        let held = recovered(&f, &lost).await;
        assert_eq!((held.state.as_str(), held.retry), ("head_changed", None));
        let input = retried(&held, &issued, &"0".repeat(64), 213, 1);
        assert!(
            f.domain
                .start_shared_demand(
                    &f.owner.p,
                    &f.policy,
                    &lost.offer.demand_id,
                    input,
                    &m.gateway
                )
                .await
                .is_err()
        );
        assert_eq!(
            work_items(&f, &format!("$unknown_lost_{asks}")).await,
            0,
            "never replayed"
        );
        f.domain.reset_management_test_clock().await.unwrap();
    }
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_retry_cap_ends_the_event_and_the_queue_moves_on() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "cap_lost").await;
    retain(&f, &r, &m, "cap_next").await;
    let lost = demand(&f).await;
    let mut attempt = start_lapsed(&f, &m, &lost, start_input(&lost, &d, &stopped)).await;
    let mut ledger = 210;
    for n in 1..=MAX_DEMAND_RETRIES {
        let reply = retry(
            &f,
            &lost,
            &attempt,
            n,
            unstarted(&f, &attempt, ledger).await,
        )
        .await
        .unwrap();
        assert_eq!(
            (reply.demand.state.as_str(), reply.demand.retry),
            ("retry_offered", Some(n))
        );
        let input = retried(
            &reply.demand,
            &attempt,
            &reply.acknowledgement.receipt_digest,
            ledger + 1,
            n,
        );
        attempt = start_lapsed(&f, &m, &reply.demand, input).await;
        ledger += 10;
    }
    let evidence = unstarted(&f, &attempt, ledger).await;
    let reply = retry(&f, &lost, &attempt, MAX_DEMAND_RETRIES + 1, evidence)
        .await
        .unwrap();
    assert_eq!(reply.demand.state, "head_changed", "the cap ends the event");
    assert_eq!(work_items(&f, "$cap_lost").await, 0);
    // Its sender reads which record ended it and may send it again; the
    // resource's owner, who did not send it, may not.
    let room = work::message(&f, &r, "scope").await.room_id;
    for (reader, again) in [(&f.outsider.p, true), (&f.owner.p, false)] {
        assert_eq!(
            status_of(&f, &room, reader, "$cap_lost").await,
            json!(["blocked", "head_changed", "retry_exhausted", again])
        );
    }
    let next = next_offer(&f).await;
    assert_eq!(next.offer.event_id, "$cap_next");
    assert_eq!(
        next.offer.predecessor_command_id,
        attempt.command.command_id
    );
    let started = f
        .domain
        .start_shared_demand(
            &f.owner.p,
            &f.policy,
            &next.offer.demand_id,
            after(
                &next,
                &attempt,
                &reply.acknowledgement.receipt_digest,
                "",
                ledger + 1,
            ),
            &m.gateway,
        )
        .await
        .unwrap();
    assert!(started.execution_allowed);
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_stop_refuses_a_retry_and_ends_a_running_one() {
    for running in [false, true] {
        let (f, r, _admin, a, m) = Box::pin(setup()).await;
        let (d, _) = qualify(&f).await;
        let stopped = attempts::stop(&f, &d, 201).await;
        retain(&f, &r, &m, &format!("stop_lost_{running}")).await;
        let lost = demand(&f).await;
        let issued = start_lapsed(&f, &m, &lost, start_input(&lost, &d, &stopped)).await;
        let evidence = unstarted(&f, &issued, 210).await;
        let stop = || async {
            f.domain
                .change_shared_run_control(
                    &f.owner.p,
                    &f.policy,
                    &a.id,
                    intake_tests::change("retry_stop", 2, "paused"),
                    &m.gateway,
                )
                .await
                .unwrap();
        };
        if !running {
            stop().await;
            let reply = retry(&f, &lost, &issued, 1, evidence).await.unwrap();
            assert_ne!(
                reply.demand.state, "retry_offered",
                "a stopped Run never reopens its event"
            );
            assert_eq!(reply.demand.retry, None);
            continue;
        }
        let reply = retry(&f, &lost, &issued, 1, evidence).await.unwrap();
        let started = f
            .domain
            .start_shared_demand(
                &f.owner.p,
                &f.policy,
                &lost.offer.demand_id,
                retried(
                    &reply.demand,
                    &issued,
                    &reply.acknowledgement.receipt_digest,
                    211,
                    1,
                ),
                &m.gateway,
            )
            .await
            .unwrap();
        assert!(started.execution_allowed);
        stop().await;
        let polled = attempt_poll(&f).await;
        assert_eq!(polled.command.command_id, started.command.command_id);
        assert!(
            polled.cleanup_allowed && !polled.execution_allowed,
            "the retried attempt loses its authority at once"
        );
        assert!(
            record(&f, &started, attempts::result(&started, "qualified", 220))
                .await
                .unwrap()
                .activity
                .is_none()
        );
        assert_eq!(work_items(&f, &format!("$stop_lost_{running}")).await, 0);
    }
}

async fn advertised(f: &Fixture, m: &MatrixFixture) -> bool {
    let mut response = TestClient::get("https://example.test/hagency/api/v1/discovery")
        .add_header("host", "example.test", true)
        .send(&svc(f, m.gateway.clone()))
        .await;
    let value = response.take_json::<Value>().await.unwrap();
    value["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "shared-demand-retry-v1")
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_retry_capability_follows_its_route_and_evidence_still_records() {
    let (mut f, r, _admin, _a, m) = Box::pin(setup()).await;
    assert!(advertised(&f, &m).await);
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "gate_lost").await;
    let lost = demand(&f).await;
    let issued = start_lapsed(&f, &m, &lost, start_input(&lost, &d, &stopped)).await;
    let evidence = unstarted(&f, &issued, 210).await;
    // Any one gate of the demand route off: no capability, no route.
    f.policy = f.policy.clone().with_project_reservations(false);
    assert!(!advertised(&f, &m).await);
    assert!(matches!(
        retry(&f, &lost, &issued, 1, evidence.clone()).await,
        Err(crate::Error::Unavailable("shared_demand_retry_unavailable"))
    ));
    // The plain result route still records the never-started evidence.
    assert_eq!(
        record(&f, &issued, evidence).await.unwrap().state,
        "stopped"
    );
    assert_eq!(
        runtime_state(&f, &issued.command.command_id).await,
        ("stopped".into(), true)
    );
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_executor_without_retries_never_sees_them_and_ends_an_open_one() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "old_lost").await;
    retain(&f, &r, &m, "old_next").await;
    let lost = demand(&f).await;
    let issued = start_lapsed(&f, &m, &lost, start_input(&lost, &d, &stopped)).await;
    let reply = retry(&f, &lost, &issued, 1, unstarted(&f, &issued, 210).await)
        .await
        .unwrap();
    assert_eq!(reply.demand.state, "retry_offered");
    let capable = f
        .domain
        .poll_shared_demand(
            &f.owner.p,
            &f.policy,
            SharedDemandPollInput {
                after: None,
                retries: true,
                reoffers: true,
            },
        )
        .await
        .unwrap()
        .demand
        .unwrap();
    assert_eq!(
        (capable.state.as_str(), capable.retry),
        ("retry_offered", Some(1))
    );
    // An executor without retry support (a downgrade) reads no retry fields;
    // the retry it cannot run ends the event as before and the queue moves on.
    let old = f
        .domain
        .recover_shared_demand(
            &f.owner.p,
            &lost.offer.demand_id,
            SharedDemandRecoverInput {
                demand_digest: lost.demand_digest.clone(),
                retries: false,
                reoffers: false,
            },
        )
        .await
        .unwrap();
    assert_eq!((old.state.as_str(), old.retry), ("head_changed", None));
    let value = serde_json::to_value(&old).unwrap();
    assert!(
        value.get("retry").is_none(),
        "an old executor's strict status parser sees no new field"
    );
    let next = next_offer(&f).await;
    assert_eq!(next.offer.event_id, "$old_next");
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_validator_owner_refuses_to_undo_a_later_change() {
    let (f, _r, _admin, _a, _m) = Box::pin(setup()).await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    // A later versioned migration changed the validator in place.
    db.batch_execute("CREATE OR REPLACE FUNCTION hagency_agent_v1.validate_shared_demand() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END; $$")
        .await
        .unwrap();
    assert!(
        DomainStore::open(&f.url, "example.test", "_hagency_test_")
            .await
            .is_err(),
        "startup refuses to silently undo it"
    );
    // Back to this file's own body: startup accepts and keeps it.
    let sql = include_str!(
        "../migrations/domain/2026-11-19-000146_management_shared_demand_retry/up.sql"
    );
    let own = &sql[sql
        .find("CREATE OR REPLACE FUNCTION hagency_agent_v1.validate_shared_demand()")
        .unwrap()..];
    db.batch_execute(own).await.unwrap();
    DomainStore::open(&f.url, "example.test", "_hagency_test_")
        .await
        .unwrap();
}

// Time-limit rule 3: the line between what is redone and what is never
// guessed is the start of a turn. A process that was given a message and
// ended before the turn began leaves a message that runs in the next process.
async fn released(f: &Fixture, work: &str) -> i64 {
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("SELECT count(*)::bigint AS count FROM hagency_agent_v1.management_shared_demand_released_bindings WHERE work_id=$1")
        .bind::<Text, _>(work)
        .get_result::<Count>(&mut db)
        .await
        .unwrap()
        .count
}
// Attempt 0 of the oldest waiting event: its process starts, reports, is
// given the event and acknowledges it. No turn has begun. `reoffers`: the
// start says that its executor takes messages back.
async fn given(
    f: &Fixture,
    m: &MatrixFixture,
    d: &SharedRuntimeDelivery,
    stopped: &SharedProcessReceipt,
    reoffers: bool,
) -> (
    SharedDemandStatus,
    SharedAttemptDelivery,
    SharedWorkItem,
    SharedWorkInput,
) {
    let lost = demand(f).await;
    let mut input = start_input(&lost, d, stopped);
    input.reoffers = reoffers;
    let issued = f
        .domain
        .start_shared_demand(
            &f.owner.p,
            &f.policy,
            &lost.offer.demand_id,
            input,
            &m.gateway,
        )
        .await
        .unwrap();
    let activity = record(f, &issued, attempts::result(&issued, "qualified", 210))
        .await
        .unwrap()
        .activity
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
        .unwrap();
    assert_eq!(recovered(f, &lost).await.state, "bound");
    let input = SharedWorkInput {
        authority: activity.authority,
        work_id: work.id.clone(),
        work_digest: allocation_digest(&work).unwrap(),
    };
    f.domain
        .acknowledge_shared_work(&f.owner.p, &f.policy, input.clone(), &m.gateway)
        .await
        .unwrap();
    (lost, issued, work, input)
}
// The retry start that names a process which ran and stopped, from an
// executor that takes messages back.
fn after_stopped(
    o: &SharedDemandStatus,
    previous: &SharedAttemptDelivery,
    stop: &str,
    observed: i64,
    n: i64,
) -> SharedDemandStartInput {
    let mut input = after(o, previous, stop, &"d".repeat(64), observed);
    input.start.start_intent_id = format!("sdr{n}_{}", o.offer.demand_id);
    input.retry = Some(n);
    input.reoffers = true;
    input
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_work_that_never_began_runs_in_the_next_process() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "unbegun_first").await;
    retain(&f, &r, &m, "unbegun_next").await;
    let (lost, issued, first, input) = given(&f, &m, &d, &stopped, true).await;
    assert_eq!(first.event_id, "$unbegun_first");
    // The process ends before the turn began. The executor reports the stop
    // and asks for the event to run again.
    let evidence = attempts::result(&issued, "stopped", 220);
    let reply = retry(&f, &lost, &issued, 1, evidence.clone())
        .await
        .unwrap();
    assert_eq!(reply.acknowledgement.state, "stopped");
    assert_eq!(
        (
            reply.demand.state.as_str(),
            reply.demand.retry,
            reply.demand.binding.is_none()
        ),
        ("retry_offered", Some(1), true)
    );
    assert_eq!(released(&f, &first.id).await, 1);
    // The proof stands: the work that was given out can never start.
    assert!(
        f.domain
            .start_current_work(&f.owner.p, &f.policy, input, &m.gateway)
            .await
            .is_err()
    );
    // A lost reply is replayed exactly.
    let again = retry(&f, &lost, &issued, 1, evidence).await.unwrap();
    assert_eq!(again.demand.state, "retry_offered");
    // The event keeps its place: the next one is not offered before it.
    let offered = next_offer(&f).await;
    assert_eq!(
        (offered.offer.demand_id.as_str(), offered.state.as_str()),
        (lost.offer.demand_id.as_str(), "retry_offered")
    );
    let started = f
        .domain
        .start_shared_demand(
            &f.owner.p,
            &f.policy,
            &lost.offer.demand_id,
            after_stopped(
                &offered,
                &issued,
                &reply.acknowledgement.receipt_digest,
                221,
                1,
            ),
            &m.gateway,
        )
        .await
        .unwrap();
    assert!(started.execution_allowed);
    let activity = record(&f, &started, attempts::result(&started, "qualified", 230))
        .await
        .unwrap()
        .activity
        .unwrap();
    let second = f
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
    assert_eq!(second.event_id, "$unbegun_first", "the same event runs");
    assert_ne!(second.id, first.id);
    assert_ne!(second.execution_id, first.execution_id);
    assert_eq!(second.body, first.body);
    assert_eq!(work_items(&f, "$unbegun_first").await, 2);
    let bound = recovered(&f, &lost).await;
    assert_eq!(bound.state, "bound");
    let binding = bound.binding.unwrap();
    assert_eq!(
        (binding.runtime_command_id, binding.work_id),
        (started.command.command_id.clone(), second.id.clone())
    );
    // This time the turn begins, and from here nothing is redone: when this
    // process ends, a retry that is asked for changes nothing.
    let input = SharedWorkInput {
        authority: activity.authority,
        work_id: second.id.clone(),
        work_digest: allocation_digest(&second).unwrap(),
    };
    f.domain
        .acknowledge_shared_work(&f.owner.p, &f.policy, input.clone(), &m.gateway)
        .await
        .unwrap();
    f.domain
        .start_current_work(&f.owner.p, &f.policy, input, &m.gateway)
        .await
        .unwrap();
    let ended = retry(
        &f,
        &lost,
        &started,
        2,
        attempts::result(&started, "stopped", 240),
    )
    .await
    .unwrap();
    assert_eq!(
        (ended.demand.state.as_str(), ended.demand.retry),
        ("bound", Some(1))
    );
    assert_eq!(released(&f, &second.id).await, 0);
    assert_eq!(work_items(&f, "$unbegun_first").await, 2);
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_released_work_is_a_waiting_event_again_for_a_stop_and_a_plain_report() {
    for stop in [true, false] {
        let (f, r, _admin, a, m) = Box::pin(setup()).await;
        let (d, _) = qualify(&f).await;
        let stopped = attempts::stop(&f, &d, 201).await;
        retain(&f, &r, &m, &format!("released_{stop}")).await;
        let (lost, issued, first, _) = given(&f, &m, &d, &stopped, true).await;
        let event = format!("$released_{stop}");
        // The executor reports on the plain result route that the process
        // ended before its turn: the message is given back.
        let evidence = attempts::result(&issued, "stopped", 220);
        record(&f, &issued, evidence.clone()).await.unwrap();
        assert_eq!(released(&f, &first.id).await, 1);
        assert_eq!(
            fence_says(&fence_facts(&f, &issued.command.command_id).await),
            ("computer".into(), 1, 0)
        );
        if stop {
            // A Stop cancels it with every other waiting message, and a
            // retry asked for afterwards opens nothing.
            f.domain
                .change_shared_run_control(
                    &f.owner.p,
                    &f.policy,
                    &a.id,
                    intake_tests::change("released_stop", 2, "paused"),
                    &m.gateway,
                )
                .await
                .unwrap();
            assert_eq!(recovered(&f, &lost).await.state, "cancelled");
            let reply = retry(&f, &lost, &issued, 1, evidence).await.unwrap();
            assert_eq!(
                (reply.demand.state.as_str(), reply.demand.retry),
                ("cancelled", None)
            );
            assert_eq!(retries_opened(&f, &lost.offer.demand_id).await, 0);
            assert_eq!(
                status_of(&f, &first.room_id, &f.outsider.p, &event).await,
                json!(["cancelled", "explicit_stop", "explicit_stop", false])
            );
            continue;
        }
        // Without a request for the retry, it ends at the next poll.
        assert!(
            f.domain
                .poll_shared_demand(&f.owner.p, &f.policy, SharedDemandPollInput::default())
                .await
                .unwrap()
                .demand
                .is_none()
        );
        let ended = recovered(&f, &lost).await;
        assert_eq!((ended.state.as_str(), ended.retry), ("head_changed", None));
        assert_eq!(
            status_of(&f, &first.room_id, &f.outsider.p, &event).await,
            json!(["blocked", "head_changed", "retry_not_requested", true])
        );
    }
}

/// PostgreSQL runs the triggers of one row event in the order of their
/// names. At a process's fence the release must see the work before
/// `fence_shared_work` cancels it, and the fence's record counts what both
/// did (migration 2026-12-01-000169): renamed out of that order, the release
/// would find nothing to give back, silently.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_fence_triggers_run_in_the_order_the_release_needs() {
    let (f, _r, _admin, _a, _m) = Box::pin(setup()).await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    // The row triggers that run after an update of `permanent_fence`, in the
    // order PostgreSQL runs them.
    let fired = sql_query(
        "SELECT t.tgname::text AS value FROM pg_trigger t
         WHERE t.tgrelid='hagency_agent_v1.management_shared_runtimes'::regclass AND NOT t.tgisinternal
           AND t.tgtype & 19 = 17
           AND (t.tgattr::int2[] = '{}' OR (SELECT attnum FROM pg_attribute
                WHERE attrelid=t.tgrelid AND attname='permanent_fence') = ANY(t.tgattr::int2[]))
         ORDER BY t.tgname",
    )
    .load::<Text1>(&mut db)
    .await
    .unwrap()
    .into_iter()
    .map(|row| row.value)
    .collect::<Vec<_>>();
    let at = |name: &str| {
        fired
            .iter()
            .position(|fired| fired == name)
            .unwrap_or_else(|| panic!("{name} runs at the fence: {fired:?}"))
    };
    assert!(
        at("fence_shared_release") < at("fence_shared_work")
            && at("fence_shared_work") < at("record_shared_runtime_fence"),
        "{fired:?}"
    );
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_binding_and_its_event_are_released_only_with_the_proof() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "guarded").await;
    let (lost, _issued, work, _) = given(&f, &m, &d, &stopped, true).await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    // The process lives: nothing may be released by hand.
    for statement in [
        "DELETE FROM hagency_agent_v1.management_shared_demand_bindings WHERE work_id=$1",
        "DELETE FROM hagency_agent_v1.management_shared_event_pins WHERE work_id=$1",
        "INSERT INTO hagency_agent_v1.management_shared_demand_released_bindings SELECT work_id,demand_id,runtime_id,payload,digest,1 FROM hagency_agent_v1.management_shared_demand_bindings WHERE work_id=$1",
        "UPDATE hagency_agent_v1.management_shared_intake SET state='pending',reason=NULL WHERE id=(SELECT d.intake_id FROM hagency_agent_v1.management_shared_demands d JOIN hagency_agent_v1.management_shared_demand_bindings b ON b.demand_id=d.id WHERE b.work_id=$1)",
    ] {
        assert!(
            sql_query(statement)
                .bind::<Text, _>(&work.id)
                .execute(&mut db)
                .await
                .is_err(),
            "{statement}"
        );
    }
    assert_eq!(recovered(&f, &lost).await.state, "bound");
    assert_eq!(released(&f, &work.id).await, 0);
}

const REOFFERS_UP: &str =
    include_str!("../migrations/domain/2026-12-01-000169_unstarted_work_returns_to_queue/up.sql");
const REOFFERS_DOWN: &str =
    include_str!("../migrations/domain/2026-12-01-000169_unstarted_work_returns_to_queue/down.sql");
const WORK_CAUSE_UP: &str =
    include_str!("../migrations/domain/2026-11-30-000164_work_given_up_at_its_period/up.sql");
const WORK_CAUSE_DOWN: &str =
    include_str!("../migrations/domain/2026-11-30-000164_work_given_up_at_its_period/down.sql");
const CANDIDATE_CONTROL_UP: &str = include_str!(
    "../migrations/domain/2026-11-30-000165_encrypted_messages_of_a_stopped_agent/up.sql"
);
const CANDIDATE_CONTROL_DOWN: &str = include_str!(
    "../migrations/domain/2026-11-30-000165_encrypted_messages_of_a_stopped_agent/down.sql"
);
const SENT_AGAIN_UP: &str =
    include_str!("../migrations/domain/2026-11-30-000166_messages_sent_again/up.sql");
const SENT_AGAIN_DOWN: &str =
    include_str!("../migrations/domain/2026-11-30-000166_messages_sent_again/down.sql");
/// Every function, trigger, column, constraint, index and relation of the
/// agent schema, one line each, in a fixed order.
const SCHEMA_OBJECTS: &str = "SELECT x AS value FROM (
  SELECT 'function '||p.oid::regprocedure::text||' '||md5(pg_get_functiondef(p.oid)) AS x
   FROM pg_proc p WHERE p.pronamespace='hagency_agent_v1'::regnamespace AND p.prokind IN ('f','p')
  UNION ALL SELECT 'trigger '||t.tgrelid::regclass::text||' '||pg_get_triggerdef(t.oid)||' '||t.tgenabled::text
   FROM pg_trigger t JOIN pg_class c ON c.oid=t.tgrelid
   WHERE c.relnamespace='hagency_agent_v1'::regnamespace AND NOT t.tgisinternal
  UNION ALL SELECT 'column '||table_name||'.'||column_name||' '||data_type||' '||is_nullable||' '||coalesce(column_default,'')
   FROM information_schema.columns WHERE table_schema='hagency_agent_v1'
  UNION ALL SELECT 'constraint '||conrelid::regclass::text||' '||conname||' '||pg_get_constraintdef(oid)
   FROM pg_constraint WHERE connamespace='hagency_agent_v1'::regnamespace
  UNION ALL SELECT 'index '||indexdef FROM pg_indexes WHERE schemaname='hagency_agent_v1'
  UNION ALL SELECT 'relation '||relname::text||' '||relkind::text FROM pg_class
   WHERE relnamespace='hagency_agent_v1'::regnamespace AND relkind IN ('r','v','m','S','p')
 ) s ORDER BY x";
async fn schema_objects(db: &mut AsyncPgConnection) -> Vec<String> {
    sql_query(SCHEMA_OBJECTS)
        .load::<Text1>(db)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.value)
        .collect()
}
fn same_schema(before: &[String], after: &[String], step: &str) {
    let only = |a: &[String], b: &[String]| {
        a.iter()
            .filter(|x| !b.contains(x))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert!(
        before == after,
        "{step}: only before {:?}; only after {:?}",
        only(before, after),
        only(after, before)
    );
}
/// The refusal of the guard on work starts when work `id` is started, with
/// every other rule of the work table set aside (as if the work had somehow
/// not been cancelled); `None` when the start would be taken. Undone after.
async fn guarded_start(db: &mut AsyncPgConnection, id: &str) -> Option<String> {
    db.batch_execute(
        "SAVEPOINT guarded_start;
         ALTER TABLE hagency_agent_v1.management_shared_work DISABLE TRIGGER USER;
         ALTER TABLE hagency_agent_v1.management_shared_work ENABLE TRIGGER fence_shared_unissued_work",
    )
    .await
    .unwrap();
    let refused = sql_query(
        "UPDATE hagency_agent_v1.management_shared_work SET started_at_ms=created_at_ms+1 \
         WHERE id=$1 AND started_at_ms IS NULL",
    )
    .bind::<Text, _>(id)
    .execute(db)
    .await
    .map_or_else(
        |e| Some(e.to_string()),
        |rows| {
            assert_eq!(rows, 1, "the work is there, not started");
            None
        },
    );
    db.batch_execute("ROLLBACK TO SAVEPOINT guarded_start")
        .await
        .unwrap();
    refused
}

/// A message whose sender has recorded that they sent it again to its Agent
/// (migration 2026-11-30-000166) is never retried: the copy runs instead.
/// The status offers a copy only of a message that has ended, so such a
/// record comes from outside that offer. Recorded while its process holds
/// it, the message is not given back at the fence and ends as before
/// (`never_started`). Recorded before the evidence that would open its retry
/// (of a process that stopped after it was given back, or of an attempt that
/// never reported a process), it ends there as if its executor had not asked
/// for the retry (head_changed, `retry_not_requested`). Recorded once the
/// retry is offered, the retry's start is refused and the next read ends it
/// so. Its sender is told that they sent it again and offered nothing, and
/// the next message is offered.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_message_sent_again_is_never_retried() {
    for when in ["held", "given_back", "retry_offered", "unreported"] {
        let (f, r, _admin, _a, m) = Box::pin(setup()).await;
        let (d, _) = qualify(&f).await;
        let stopped = attempts::stop(&f, &d, 201).await;
        let (first, next) = (format!("sent_{when}"), format!("after_{when}"));
        retain(&f, &r, &m, &first).await;
        retain(&f, &r, &m, &next).await;
        let event = format!("${first}");
        let (lost, issued, work) = if when == "unreported" {
            let lost = demand(&f).await;
            let input = start_input(&lost, &d, &stopped);
            (lost.clone(), start_lapsed(&f, &m, &lost, input).await, None)
        } else {
            let (lost, issued, work, _) = given(&f, &m, &d, &stopped, true).await;
            (lost, issued, Some(work))
        };
        assert_eq!(lost.offer.event_id, event);
        let room = text(
            &f,
            "SELECT event_payload::jsonb->>'room_id' AS value FROM hagency_agent_v1.management_shared_intake WHERE event_id=$1",
            &event,
        )
        .await
        .expect("the message has a room");
        let agent = text(
            &f,
            "SELECT puppet_mxid AS value FROM hagency_agent_v1.management_agent_matrix WHERE assignment_id=$1",
            &issued.command.assignment_id,
        )
        .await
        .expect("the Agent has a Matrix ID");
        let sent_again = async || {
            let input = serde_json::from_value(json!({
                "roomId": room,
                "eventId": event,
                "copyEventId": format!("${first}_copy"),
                "agents": [agent],
            }))
            .unwrap();
            let reply = f
                .domain
                .record_shared_sent_again(&f.outsider.p, input)
                .await
                .unwrap();
            assert_eq!(reply["recorded"], json!([agent]), "{when}");
        };
        let evidence = if work.is_some() {
            attempts::result(&issued, "stopped", 220)
        } else {
            unstarted(&f, &issued, 210).await
        };
        match when {
            "held" => {
                sent_again().await;
                let reply = retry(&f, &lost, &issued, 1, evidence).await.unwrap();
                assert_ne!(reply.demand.state, "retry_offered");
            }
            "given_back" => {
                // Its computer reports that the process ended before the
                // turn: the message is given back. Then it is recorded, and
                // then the computer asks for the retry.
                record(&f, &issued, evidence.clone()).await.unwrap();
                sent_again().await;
                let reply = retry(&f, &lost, &issued, 1, evidence).await.unwrap();
                assert_eq!(reply.demand.state, "head_changed");
            }
            "retry_offered" => {
                let reply = retry(&f, &lost, &issued, 1, evidence).await.unwrap();
                assert_eq!(reply.demand.state, "retry_offered");
                sent_again().await;
                let refused = f
                    .domain
                    .start_shared_demand(
                        &f.owner.p,
                        &f.policy,
                        &lost.offer.demand_id,
                        after_stopped(
                            &reply.demand,
                            &issued,
                            &reply.acknowledgement.receipt_digest,
                            221,
                            1,
                        ),
                        &m.gateway,
                    )
                    .await;
                assert!(
                    matches!(
                        refused,
                        Err(crate::Error::Conflict("shared_demand_not_current"))
                    ),
                    "{refused:?}"
                );
            }
            _ => {
                sent_again().await;
                let reply = retry(&f, &lost, &issued, 1, evidence).await.unwrap();
                assert_eq!(reply.demand.state, "head_changed");
            }
        }
        let offered = next_offer(&f).await;
        assert_eq!(offered.offer.event_id, format!("${next}"), "{when}");
        let status = status_of(&f, &room, &f.outsider.p, &event).await;
        if let (Some(work), "held") = (&work, when) {
            assert_eq!(released(&f, &work.id).await, 0);
            assert!(still_bound(&f, &work.id).await);
            assert_eq!(work_state(&f, &work.id).await, "cancelled");
            assert_eq!(
                status,
                json!(["cancelled", "never_started", "never_started", false])
            );
            assert!(logged(&lost.offer.demand_id).is_empty());
        } else {
            assert_eq!(recovered(&f, &lost).await.state, "head_changed", "{when}");
            assert_eq!(
                block_payload(&f, &lost.offer.demand_id).await.as_deref(),
                Some("\"retry_not_requested\""),
                "{when}"
            );
            assert_eq!(
                status,
                json!(["blocked", "head_changed", "retry_not_requested", false]),
                "{when}"
            );
        }
        if let (Some(work), "given_back" | "retry_offered") = (&work, when) {
            assert_eq!(released(&f, &work.id).await, 1, "{when}");
            assert_eq!(
                logged(&lost.offer.demand_id),
                vec![
                    ("released".into(), None),
                    ("ended".into(), Some("retry_not_requested".into()))
                ],
                "{when}"
            );
        }
        let query = serde_json::from_value(json!({"roomId": room})).unwrap();
        let read = f
            .domain
            .shared_approvals(&f.outsider.p, query)
            .await
            .unwrap();
        let row = read["executions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["eventId"] == event)
            .cloned()
            .unwrap();
        assert_eq!(row["sentAgain"], true, "{row}");
        assert!(row.get("notOfferedBecause").is_none(), "{row}");
    }
}

/// A check of whether a message is given back that fails in the database
/// gives nothing back, and the fence goes ahead as it would have: the checks
/// run under a savepoint, so their error does not abort the transaction that
/// makes the fence. Here the records of messages sent again cannot be read
/// while the process that holds a message is fenced, once by its computer's
/// report that it stopped and once by the server's time bound. The same
/// fence with the records readable gives the message back.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_release_check_that_fails_gives_nothing_back_and_the_fence_goes_ahead() {
    let rename =
        |from: &str, to: &str| format!("ALTER TABLE hagency_agent_v1.{from} RENAME TO {to}");
    for fence in ["report", "time_bound"] {
        let mut fenced = Vec::new();
        for readable in [true, false] {
            let (f, r, _admin, _a, m) = Box::pin(setup()).await;
            let (d, _) = qualify(&f).await;
            let stopped = attempts::stop(&f, &d, 201).await;
            retain(&f, &r, &m, &format!("check_{fence}_{readable}")).await;
            let (lost, issued, work, _) = given(&f, &m, &d, &stopped, true).await;
            let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
            if !readable {
                db.batch_execute(&rename(
                    "management_shared_sent_again",
                    "management_shared_sent_again_unreadable",
                ))
                .await
                .unwrap();
            }
            // Nothing may panic until the table has its name back: the tests
            // after this one share the database.
            let made = if fence == "report" {
                record(&f, &issued, attempts::result(&issued, "stopped", 220))
                    .await
                    .map(|_| ())
            } else {
                let at = issued.command.expires_at_ms + 30_000 + 180_000 + 1_000;
                let made = f.domain.set_management_test_clock(at).await;
                for _ in 0..if made.is_ok() { 64 } else { 0 } {
                    if runtime_state(&f, &issued.command.command_id).await.0 == "stopped" {
                        break;
                    }
                    let _ = f.domain.sweep_shared_attempt_timeouts().await;
                }
                made
            };
            if !readable {
                db.batch_execute(&rename(
                    "management_shared_sent_again_unreadable",
                    "management_shared_sent_again",
                ))
                .await
                .unwrap();
            }
            let case = format!("{fence}, readable: {readable}");
            made.unwrap_or_else(|e| panic!("{case}: {e:?}"));
            let runtime = runtime_state(&f, &issued.command.command_id).await;
            assert_eq!(runtime, ("stopped".into(), true), "{case}");
            assert_eq!(released(&f, &work.id).await, i64::from(readable), "{case}");
            assert_eq!(still_bound(&f, &work.id).await, !readable, "{case}");
            let log = logged(&lost.offer.demand_id);
            assert_eq!(
                matches!(log.as_slice(), [(kind, _), ..] if kind == "released"),
                readable,
                "{case}: {log:?}"
            );
            fenced.push((runtime, work_state(&f, &work.id).await));
        }
        assert_eq!(fenced[0], fenced[1], "{fence}");
    }
}

/// Going back. The re-offer's migration, 000169, is newer than main's 000164
/// (the record of work given up at its period), 000165 (the run control an
/// encrypted message's candidate arrived under) and 000166 (messages sent
/// again), and touches nothing of theirs, nor they of it. Going back from it
/// takes its down step alone, which gives main's schema and keeps the guard
/// on work starts refusing work that was given back, as it keeps that record.
/// The up steps in version order, each run once more, give the same schema;
/// the down steps, newest first, give main's and then the schema before
/// 000164. A database that ran an earlier draft of 000169 numbered 000163 had
/// its objects before main's three: up in that order and 000169 over it, the
/// schema is the same, and 000169's down step alone again gives main's. All
/// of it runs in one transaction that is rolled back.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_reoffer_migration_goes_back_alone_and_keeps_given_back_work_unstarted() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "back_down").await;
    let (lost, issued, work, _) = given(&f, &m, &d, &stopped, true).await;
    retry(
        &f,
        &lost,
        &issued,
        1,
        attempts::result(&issued, "stopped", 220),
    )
    .await
    .unwrap();
    assert_eq!(released(&f, &work.id).await, 1);
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute("BEGIN").await.unwrap();
    let current = schema_objects(&mut db).await;
    let refused = |e: &Option<String>| {
        e.as_deref()
            .is_some_and(|e| e.contains("shared_work_definitively_not_started"))
    };
    assert!(refused(&guarded_start(&mut db, &work.id).await));
    // Back from 000169 alone: main's schema.
    db.batch_execute(REOFFERS_DOWN).await.unwrap();
    let main_schema = schema_objects(&mut db).await;
    let has = |line: &str| main_schema.iter().any(|x| x.starts_with(line));
    assert!(has("relation management_shared_demand_released_bindings r"));
    assert!(has(
        "function hagency_agent_v1.shared_agent_serves(text,text,bigint)"
    ));
    assert!(!has(
        "trigger hagency_agent_v1.management_shared_runtimes CREATE TRIGGER fence_shared_release"
    ));
    // What main's three add stays.
    let mains = [
        "column management_shared_work_expiries.cause",
        "column management_shared_e2ee_candidates.control_revision",
        "relation management_shared_sent_again r",
    ];
    for line in mains {
        assert!(current.iter().any(|x| x.starts_with(line)), "{line}");
        assert!(has(line), "{line}");
    }
    // The work that was given back still cannot start.
    assert!(refused(&guarded_start(&mut db, &work.id).await));
    // Then main's three, newest first.
    for step in [SENT_AGAIN_DOWN, CANDIDATE_CONTROL_DOWN, WORK_CAUSE_DOWN] {
        db.batch_execute(step).await.unwrap();
    }
    let down = schema_objects(&mut db).await;
    for line in mains {
        assert!(!down.iter().any(|x| x.starts_with(line)), "{line}");
    }
    // Up in version order, each once more: the schema the database had.
    let main = [
        WORK_CAUSE_UP,
        CANDIDATE_CONTROL_UP,
        SENT_AGAIN_UP,
        REOFFERS_UP,
    ];
    for step in main.iter().cycle().take(8) {
        db.batch_execute(step).await.unwrap();
    }
    same_schema(&current, &schema_objects(&mut db).await, "version order");
    // Down, newest first.
    db.batch_execute(REOFFERS_DOWN).await.unwrap();
    same_schema(&main_schema, &schema_objects(&mut db).await, "000169 down");
    for step in [SENT_AGAIN_DOWN, CANDIDATE_CONTROL_DOWN, WORK_CAUSE_DOWN] {
        db.batch_execute(step).await.unwrap();
    }
    same_schema(&down, &schema_objects(&mut db).await, "down, newest first");
    // As on a database that ran the draft numbered 000163 before main's
    // three: the re-offer's objects first, then main's, then 000169.
    for step in [REOFFERS_UP].iter().chain(&main) {
        db.batch_execute(step).await.unwrap();
    }
    same_schema(&current, &schema_objects(&mut db).await, "the draft first");
    db.batch_execute(REOFFERS_DOWN).await.unwrap();
    same_schema(
        &main_schema,
        &schema_objects(&mut db).await,
        "000169 down after the draft",
    );
    db.batch_execute("ROLLBACK").await.unwrap();
    assert_eq!(released(&f, &work.id).await, 1);
}

#[derive(QueryableByName)]
struct Text1 {
    #[diesel(sql_type=Text)]
    value: String,
}
async fn text(f: &Fixture, query: &str, id: &str) -> Option<String> {
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query(query)
        .bind::<Text, _>(id)
        .load::<Text1>(&mut db)
        .await
        .unwrap()
        .pop()
        .map(|row| row.value)
}
async fn work_state(f: &Fixture, work: &str) -> String {
    text(
        f,
        "SELECT state AS value FROM hagency_agent_v1.management_shared_work WHERE id=$1",
        work,
    )
    .await
    .unwrap()
}
async fn block_payload(f: &Fixture, demand: &str) -> Option<String> {
    text(f, "SELECT payload AS value FROM hagency_agent_v1.management_shared_demand_blocks WHERE demand_id=$1", demand).await
}
async fn still_bound(f: &Fixture, work: &str) -> bool {
    text(f, "SELECT demand_id AS value FROM hagency_agent_v1.management_shared_demand_bindings WHERE work_id=$1", work)
        .await
        .is_some()
}
// The end of the last result ticket handed out for `runtime`.
async fn tickets_end(f: &Fixture, runtime: &str) -> i64 {
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("SELECT coalesce(max(expires_at_ms),0) AS count FROM hagency_agent_v1.management_shared_result_tickets WHERE runtime_id=$1")
        .bind::<Text, _>(runtime)
        .get_result::<Count>(&mut db)
        .await
        .unwrap()
        .count
}
// The server's time bound stops `issued`, whose process went silent.
async fn time_bound(f: &Fixture, issued: &SharedAttemptDelivery) -> i64 {
    let at = issued.command.expires_at_ms + 30_000 + 180_000 + 1_000;
    f.domain.set_management_test_clock(at).await.unwrap();
    for _ in 0..64 {
        if runtime_state(f, &issued.command.command_id).await.0 == "stopped" {
            break;
        }
        let _ = f.domain.sweep_shared_attempt_timeouts().await;
    }
    assert_eq!(
        runtime_state(f, &issued.command.command_id).await,
        ("stopped".into(), true)
    );
    at
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_start_that_does_not_take_messages_back_keeps_them_as_before() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "kept_first").await;
    retain(&f, &r, &m, "kept_next").await;
    let (lost, issued, first, input) = given(&f, &m, &d, &stopped, false).await;
    // Its executor cannot ask for a retry of a process that ran: refused,
    // and nothing is recorded.
    let evidence = attempts::result(&issued, "stopped", 220);
    assert!(matches!(
        retry(&f, &lost, &issued, 1, evidence.clone()).await,
        Err(crate::Error::Invalid("invalid_shared_demand_retry"))
    ));
    assert_eq!(
        runtime_state(&f, &issued.command.command_id).await,
        ("qualified".into(), false)
    );
    // The process ends before the turn: the message stays with it and ends.
    record(&f, &issued, evidence).await.unwrap();
    assert_eq!(released(&f, &first.id).await, 0);
    assert_eq!(
        fence_says(&fence_facts(&f, &issued.command.command_id).await),
        ("computer".into(), 0, 0)
    );
    assert!(still_bound(&f, &first.id).await);
    assert_eq!(work_state(&f, &first.id).await, "cancelled");
    assert_eq!(recovered(&f, &lost).await.state, "bound");
    assert_eq!(
        status_of(&f, &first.room_id, &f.outsider.p, "$kept_first").await,
        json!(["cancelled", "never_started", "never_started", true])
    );
    assert!(
        f.domain
            .start_current_work(&f.owner.p, &f.policy, input, &m.gateway)
            .await
            .is_err()
    );
    assert_eq!(next_offer(&f).await.offer.event_id, "$kept_next");
}

/// The SQL query of the operations guide (`docs/OPERATIONS.md`) that
/// contains `marker`, as the guide gives it; the Chinese guide gives the
/// same queries.
/// Whether the operations guide's settle query counts `demand`: 1 or 0.
async fn guide_counts(f: &Fixture, demand: &str) -> usize {
    let counted = guide_query("management_shared_demand_retry_starts").replacen(
        "SELECT count(*)",
        "SELECT d.id AS value",
        1,
    );
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query(&counted)
        .load::<Text1>(&mut db)
        .await
        .unwrap()
        .iter()
        .filter(|row| row.value == demand)
        .count()
}

fn guide_query(marker: &str) -> String {
    fn queries(guide: &str) -> Vec<&str> {
        guide
            .split("```sql\n")
            .skip(1)
            .map(|block| &block[..block.find("```").unwrap()])
            .collect()
    }
    let english = queries(include_str!("../../../docs/OPERATIONS.md"));
    assert_eq!(
        english,
        queries(include_str!("../../../docs/OPERATIONS.zh-CN.md")),
        "both guides give the same queries"
    );
    let mut found = english.into_iter().filter(|query| query.contains(marker));
    let query = found
        .next()
        .unwrap()
        .trim()
        .trim_end_matches(';')
        .to_string();
    assert!(found.next().is_none(), "one query contains {marker}");
    query
}

/// A message whose release fails ends as it did before, and the operator
/// learns of it: the service logs a warning with its ids and the SQLSTATE,
/// the fence record counts it, and the query of the operations guide finds
/// it.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_message_that_cannot_be_given_back_is_logged_and_found() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "not_given_back").await;
    let (lost, issued, first, _) = given(&f, &m, &d, &stopped, true).await;
    // A fault in the release of this one message only.
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(&format!(
        "CREATE FUNCTION hagency_agent_v1.test_refuse_release() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN IF NEW.work_id='{}' THEN RAISE EXCEPTION 'refused by the test' USING ERRCODE='P0001'; END IF; RETURN NEW; END $$;
         CREATE TRIGGER test_refuse_release BEFORE INSERT ON hagency_agent_v1.management_shared_demand_released_bindings
          FOR EACH ROW EXECUTE FUNCTION hagency_agent_v1.test_refuse_release();",
        first.id
    ))
    .await
    .unwrap();
    let recorded = record(&f, &issued, attempts::result(&issued, "stopped", 220)).await;
    db.batch_execute(
        "DROP TRIGGER test_refuse_release ON hagency_agent_v1.management_shared_demand_released_bindings;
         DROP FUNCTION hagency_agent_v1.test_refuse_release();",
    )
    .await
    .unwrap();
    recorded.unwrap();
    // It ends as before: still bound to the process that ended.
    assert_eq!(released(&f, &first.id).await, 0);
    assert!(still_bound(&f, &first.id).await);
    assert_eq!(work_state(&f, &first.id).await, "cancelled");
    assert_eq!(
        fence_says(&fence_facts(&f, &issued.command.command_id).await),
        ("computer".into(), 0, 1)
    );
    // The service log names it by its ids and the SQLSTATE, nothing else.
    let notes = crate::database::emitted(&lost.offer.demand_id);
    assert_eq!(
        notes,
        vec![crate::database::ReofferNote {
            kind: "release_failed".into(),
            demand: Some(lost.offer.demand_id.clone()),
            work: Some(first.id.clone()),
            runtime: Some(issued.command.command_id.clone()),
            reason: Some("P0001".into()),
        }]
    );
    // The guide's query finds it.
    #[derive(QueryableByName)]
    struct Found {
        #[diesel(sql_type = Text)]
        runtime_id: String,
        #[diesel(sql_type = Text)]
        demand_id: String,
        #[diesel(sql_type = Text)]
        work_id: String,
        #[diesel(sql_type = Text)]
        event_id: String,
    }
    let found = sql_query(guide_query("releaseFailed"))
        .load::<Found>(&mut db)
        .await
        .unwrap()
        .into_iter()
        .filter(|row| row.runtime_id == issued.command.command_id)
        .map(|row| (row.demand_id, row.work_id, row.event_id))
        .collect::<Vec<_>>();
    assert_eq!(
        found,
        vec![(
            lost.offer.demand_id.clone(),
            first.id.clone(),
            "$not_given_back".to_string()
        )]
    );
}

/// After the re-offer is switched off, an operator waits for the query of the
/// operations guide to return 0 before moving the binary back. It counts
/// every message that waits for its executor after its process stopped, by
/// the condition of the sweep's one bounded wait: here one whose process
/// said it takes messages back and stopped before it was given the message
/// (one given back and one whose attempt never reported a process are
/// counted too), until that wait ends it. An older binary would end this one
/// at once, without the retry its executor may still ask for.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_guide_counts_a_wait_for_the_executor_until_it_lapses() {
    let (mut f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "settle").await;
    let waiting = demand(&f).await;
    let issued = start_lapsed(
        &f,
        &m,
        &waiting,
        reoffering(start_input(&waiting, &d, &stopped)),
    )
    .await;
    // The process reports and goes silent before it is given the message;
    // the time bound stops it, and the message waits for the executor.
    f.domain
        .set_management_test_clock(issued.command.issued_at_ms + 1_000)
        .await
        .unwrap();
    record(&f, &issued, attempts::result(&issued, "qualified", 210))
        .await
        .unwrap();
    let at = time_bound(&f, &issued).await;
    f.policy = f.policy.clone().with_shared_demand_reoffers(false);
    assert_eq!(recovered(&f, &waiting).await.state, "start_committed");
    // The guide's count, by message.
    assert_eq!(guide_counts(&f, &waiting.offer.demand_id).await, 1);
    // Nothing was given back: a count of messages given back misses it.
    assert_eq!(
        count(
            &f,
            "SELECT count(*)::bigint AS count FROM hagency_agent_v1.management_shared_demand_released_bindings WHERE demand_id=$1",
            &waiting.offer.demand_id
        )
        .await,
        0
    );
    // The bounded wait ends it, with the re-offer off, and the count is 0.
    f.domain
        .set_management_test_clock(at + 180_000)
        .await
        .unwrap();
    f.domain.sweep_shared_attempt_timeouts().await.unwrap();
    f.domain.reset_management_test_clock().await.unwrap();
    assert_eq!(
        block_payload(&f, &waiting.offer.demand_id).await.as_deref(),
        Some("\"retry_lapsed\"")
    );
    assert_eq!(guide_counts(&f, &waiting.offer.demand_id).await, 0);
}

/// A computer blocks a message in answer to an offer: one not yet started
/// (`offered`), or a retry (`retry_offered`). A message given back is offered
/// again once its computer asks for the retry; until then it waits for that
/// computer's evidence (`start_committed`), and a block is refused as for any
/// started message.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_message_given_back_is_blocked_once_it_is_offered_again() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "blocked_again").await;
    let (lost, issued, first, _) = given(&f, &m, &d, &stopped, true).await;
    // The stop comes on the plain route: the message is given back and
    // waits for the computer.
    let evidence = attempts::result(&issued, "stopped", 220);
    record(&f, &issued, evidence.clone()).await.unwrap();
    assert_eq!(released(&f, &first.id).await, 1);
    let waiting = recovered(&f, &lost).await;
    assert_eq!(waiting.state, "start_committed");
    let block = |o: &SharedDemandStatus| SharedDemandBlockInput {
        demand_digest: o.demand_digest.clone(),
        expected_control_revision: o.offer.control_revision,
        reason: "usage_unrepresentable".into(),
        budget: None,
        retries: true,
        reoffers: true,
    };
    assert!(conflict(
        f.domain
            .block_shared_demand(&f.owner.p, &lost.offer.demand_id, block(&waiting))
            .await,
        "shared_demand_changed"
    ));
    // The computer asks for the retry with that receipt: offered again, the
    // message can be blocked, and it ends so.
    let reply = retry(&f, &lost, &issued, 1, evidence).await.unwrap();
    assert_eq!(reply.demand.state, "retry_offered");
    let blocked = f
        .domain
        .block_shared_demand(&f.owner.p, &lost.offer.demand_id, block(&reply.demand))
        .await
        .unwrap();
    assert_eq!(blocked.state, "usage_unrepresentable");
    assert_eq!(
        status_of(&f, &first.room_id, &f.outsider.p, "$blocked_again").await[2],
        "usage_unrepresentable"
    );
}

/// Main's `a_block_leaves_the_end_of_a_message_whose_time_was_over` for a
/// message given back: once its retry is offered its computer may block it,
/// but a block that comes after its 24 hours are over is refused, as the
/// ends a poll would record are worked out first, and the message keeps the
/// end its status already read. The refused call records nothing.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_block_leaves_the_end_of_a_message_given_back_whose_time_was_over() {
    use crate::identity::CLAIM_WINDOW_MS;
    let (f, r, _admin, a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "block_given_back_time_over").await;
    let (lost, issued, first, _) = given(&f, &m, &d, &stopped, true).await;
    let demand = lost.offer.demand_id.clone();
    let evidence = attempts::result(&issued, "stopped", 220);
    record(&f, &issued, evidence.clone()).await.unwrap();
    assert_eq!(released(&f, &first.id).await, 1);
    let reply = retry(&f, &lost, &issued, 1, evidence).await.unwrap();
    assert_eq!(reply.demand.state, "retry_offered");
    // The message's 24 hours ended a moment after it arrived.
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(&format!(
        "ALTER TABLE hagency_agent_v1.management_shared_intake DISABLE TRIGGER USER;\
         UPDATE hagency_agent_v1.management_shared_intake SET expires_at_ms=received_at_ms+1 WHERE assignment_id='{}' AND event_id='$block_given_back_time_over';\
         ALTER TABLE hagency_agent_v1.management_shared_intake ENABLE TRIGGER USER",
        a.id,
    ))
    .await
    .unwrap();
    let received: i64 = text(
        &f,
        "SELECT q.received_at_ms::text AS value FROM hagency_agent_v1.management_shared_intake q JOIN hagency_agent_v1.management_shared_demands d ON d.intake_id=q.id WHERE d.id=$1",
        &demand,
    )
    .await
    .unwrap()
    .parse()
    .unwrap();
    let at = (received + 1 + CLAIM_WINDOW_MS + 1_000).max(db_now(&f).await + 1_000);
    f.domain.set_management_test_clock(at).await.unwrap();
    let end = async || {
        let read = status_of(
            &f,
            &first.room_id,
            &f.outsider.p,
            "$block_given_back_time_over",
        )
        .await;
        json!([read[0], read[1], read[2]])
    };
    let expired = json!(["expired", "event_expired", "event_expired"]);
    assert_eq!(end().await, expired);
    // Its intake reads as ended once those ends are worked out, so it is no
    // longer the retry that was offered.
    let refused = f
        .domain
        .block_shared_demand(
            &f.owner.p,
            &demand,
            SharedDemandBlockInput {
                demand_digest: reply.demand.demand_digest.clone(),
                expected_control_revision: reply.demand.offer.control_revision,
                reason: "usage_unrepresentable".into(),
                budget: None,
                retries: true,
                reoffers: true,
            },
        )
        .await;
    assert!(conflict(refused, "shared_demand_changed"));
    assert_eq!(end().await, expired, "the end read before the block");
    assert_eq!(intake_of(&f, &demand).await, "pending/");
    assert_eq!(block_payload(&f, &demand).await, None);
    f.domain.reset_management_test_clock().await.unwrap();
}

// The two parts of the rule by which the Agent of `assignment` serves in
// `room` now: the database's (`shared_agent_serves()`) and the service's
// check of the reservation. It serves when both say so.
async fn serves(f: &Fixture, assignment: &str, room: &str) -> (bool, bool) {
    f.domain
        .shared_agent_serves_at(assignment, room, db_now(f).await)
        .await
        .unwrap()
}

/// One rule decides whether a message is given back at its process's fence
/// and whether its sender is offered to send it again: the Agent serves, by
/// the database's part of it (`shared_agent_serves()`) and the service's
/// check of the reservation, both of which the release and the chat status
/// read. In each case the message is given back exactly when the Agent serves
/// by that rule and no budget was applied to it, and the status reads the
/// same rule. Where the database's part refuses, so does the service's; the
/// case `check` is one that only the service's check refuses (a condition
/// the database's part does not read, with the rules that guard it set
/// aside), and then nothing is given back either.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_agent_that_no_longer_serves_gets_nothing_back() {
    // (case, the Agent serves, the message is given back)
    for (case, serving, back) in [
        ("serving", true, true),
        ("stopped", false, false),
        ("room", false, false),
        ("time", false, false),
        ("withdrawn", false, false),
        ("ledger", false, false),
        ("budget", true, false),
        ("check", false, false),
    ] {
        let (mut f, r, admin, a, m) = Box::pin(setup()).await;
        f.policy = f.policy.clone().with_agent_budget_deltas(true);
        let (d, _) = qualify(&f).await;
        let stopped = attempts::stop(&f, &d, 201).await;
        let event = format!("$served_{case}");
        retain(&f, &r, &m, &event[1..]).await;
        let (_lost, issued, first, _) = given(&f, &m, &d, &stopped, true).await;
        let report = attempts::result(&issued, "stopped", 220);
        match case {
            "serving" => {
                // Its computer reports that the process ended before the turn.
                record(&f, &issued, report).await.unwrap();
            }
            "stopped" => {
                // Its owner stops it. The Stop changes the Agent's control,
                // then ends its processes: a stopped Agent is given nothing
                // back.
                f.domain
                    .change_shared_run_control(
                        &f.owner.p,
                        &f.policy,
                        &a.id,
                        intake_tests::change("served_stop", 2, "paused"),
                        &m.gateway,
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    fence_says(&fence_facts(&f, &issued.command.command_id).await),
                    ("server".into(), 0, 0)
                );
            }
            "room" => {
                // Its membership of the room is no longer confirmed (as the
                // Matrix check records it); then its process ends.
                let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
                sql_query("UPDATE hagency_agent_v1.management_agent_matrix SET state='waiting_native' WHERE assignment_id=$1")
                    .bind::<Text, _>(&a.id)
                    .execute(&mut db)
                    .await
                    .unwrap();
                record(&f, &issued, report).await.unwrap();
            }
            "time" => {
                // Its reservation's time is over: the allocation it stands
                // on has ended. Then its process ends. Nothing reads its
                // Matrix readiness in between, which would withdraw the
                // reservation for good.
                status_tests::allocation_ends(&f, &r, db_now(&f).await - 1).await;
                record(&f, &issued, report).await.unwrap();
            }
            "withdrawn" => {
                // Its manager withdraws the request: the Agent's processes
                // are fenced with it.
                f.domain
                    .cancel_managed_agent_request(
                        &f.outsider.p,
                        &f.policy,
                        &r.id,
                        crate::management_types::RevokeInput {
                            command_id: "served_cancel".into(),
                            expected_revision: r.revision,
                        },
                    )
                    .await
                    .unwrap();
                assert!(runtime_state(&f, &issued.command.command_id).await.1);
            }
            "ledger" => {
                // The executor's device replaces its ledger database: the
                // Agent is fenced, and so are its processes.
                fresh_ledger(&f).await;
                assert_eq!(
                    runtime_state(&f, &issued.command.command_id).await,
                    ("stopped".into(), true)
                );
            }
            "budget" => {
                // A budget change is applied to the Agent; then its process
                // ends.
                budget_tests::apply_delta(&f, &r, &admin, 25, 230).await;
                time_bound(&f, &issued).await;
                f.domain.reset_management_test_clock().await.unwrap();
            }
            _ => {
                // The resource its reservation was approved for is no longer
                // at the revision of its command, which only the service's
                // check reads (the rules that guard the resource are set
                // aside). Then its process ends.
                let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
                db.batch_execute(&format!(
                    "ALTER TABLE hagency_agent_v1.management_contributions DISABLE TRIGGER USER;\
                     UPDATE hagency_agent_v1.management_contributions SET resource_revision=repeat('e',64) \
                      WHERE id=(SELECT g.contribution_id FROM hagency_agent_v1.management_agent_requests r \
                       JOIN hagency_agent_v1.management_allocations al ON al.id=r.allocation_id \
                       JOIN hagency_agent_v1.management_resource_grants g ON g.id=al.grant_id WHERE r.id='{}');\
                     ALTER TABLE hagency_agent_v1.management_contributions ENABLE TRIGGER USER",
                    r.id
                ))
                .await
                .unwrap();
                time_bound(&f, &issued).await;
                f.domain.reset_management_test_clock().await.unwrap();
            }
        }
        let (part, stands) = serves(&f, &a.id, &first.room_id).await;
        assert_eq!(part && stands, serving, "{case}");
        assert_eq!(part, case == "check" || serving, "{case}");
        assert_eq!(released(&f, &first.id).await, i64::from(back), "{case}");
        let status = status_of(&f, &first.room_id, &f.outsider.p, &event).await;
        if back {
            // A waiting message again: nothing ended, nothing to send again.
            assert_eq!(status, json!(["pending", null, null, false]), "{case}");
            continue;
        }
        assert!(still_bound(&f, &first.id).await, "{case}");
        assert_eq!(work_state(&f, &first.id).await, "cancelled", "{case}");
        // It ends as before, and its sender is offered to send it again
        // exactly when the Agent serves.
        assert_eq!(
            status,
            json!(["cancelled", "never_started", "never_started", serving]),
            "{case}"
        );
    }
}

/// The rule reads a project Agent's reservation as the service's check does,
/// at the time it is given: the Agent serves until its allocation ends, and
/// from that instant on it does not. The end is moved to a minute from now,
/// before the reservation's other ends (its reserve command's and its
/// grant's), so that the allocation's end is the one read.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_agent_serves_reads_a_project_allocation_end_as_the_service_does() {
    let (f, r, _admin, a, _m) = Box::pin(setup()).await;
    let room = work::message(&f, &r, "allocation_end").await.room_id;
    let now = db_now(&f).await;
    let end = now + 60_000;
    status_tests::allocation_ends(&f, &r, end).await;
    for (at, serving) in [(now, true), (end - 1, true), (end, false)] {
        assert_eq!(
            f.domain
                .shared_agent_serves_at(&a.id, &room, at)
                .await
                .unwrap(),
            (serving, serving),
            "{} ms after now",
            at - now
        );
    }
}

/// The rule reads a pool Agent's reservation as the service's check does: it
/// serves up to the turn of its period; at the turn its reservation's time
/// is over, until its pool's grant for the next period is in place, and then
/// it serves again.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_agent_serves_reads_a_pool_reservation_across_the_turn_as_the_service_does() {
    let (f, request, assignment, _m) = Box::pin(prepared_pool_calendar(true, true)).await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    let now = now_ms();
    let turn = period_end(&mut db, &assignment.id, now).await;
    let at = async |at: i64| {
        f.domain
            .shared_agent_serves_at(&assignment.id, &request.room_id, at)
            .await
            .unwrap()
    };
    assert_eq!(at(now).await, (true, true), "before the turn");
    assert_eq!(at(turn - 1).await, (true, true), "1 ms before the turn");
    assert_eq!(at(turn).await, (false, false), "at the turn");
    renew_pool_grant(&f, &request, turn).await;
    assert_eq!(at(turn).await, (true, true), "at the turn, renewed");
    assert_eq!(at(turn - 1).await, (true, true), "before the turn, renewed");
}

/// A pool Agent whose calendar the server can no longer read (its zone is
/// one the time zone database built into the server does not know) serves
/// by the one rule, as its chat status reads it: its reservation stands,
/// read without the calendar of its grant. So a message its process held is
/// given back at that process's fence, as for any Agent that serves,
/// although the Agent's processes can take no step until its calendar can
/// be read again. It waits for its computer a bounded time, as any message
/// given back does, then ends (`retry_lapsed`), and its sender may send it
/// again.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_message_of_an_agent_whose_calendar_cannot_be_read_is_given_back() {
    let (mut f, request, assignment, m) = Box::pin(prepared_pool_calendar(true, true)).await;
    f.policy = f
        .policy
        .clone()
        .with_shared_durable_intake(true)
        .with_shared_successors(true)
        .with_shared_demands(true)
        .with_shared_demand_reoffers(true);
    f.domain
        .set_shared_demand_reoffers(f.policy.shared_demand_reoffers());
    let (d, _) = qualify(&f).await;
    let zone = d
        .command
        .reserve_command
        .pool_grant
        .as_ref()
        .and_then(|g| g.calendar.as_ref())
        .expect("its grant carries its calendar")
        .time_zone
        .clone();
    let stopped = attempts::stop(&f, &d, 201).await;
    let room = request.room_id.clone();
    let event = crate::transport::RoutedEvent {
        event_id: "$calendar_given_back".into(),
        room_id: room.clone(),
        sender_mxid: f.outsider.p.mxid.clone(),
        body: "Work on this".into(),
        mentioned_mxids: Default::default(),
        thread_root: Some("$calendar_given_back".into()),
        encrypted: false,
        is_edit: false,
    };
    f.domain
        .route_shared_event(&f.policy, &event, now_ms(), &m.gateway)
        .await
        .unwrap();
    let (lost, issued, first, _) = given(&f, &m, &d, &stopped, true).await;
    // The server no longer knows the zone. Both parts of the rule read the
    // Agent as one that serves.
    let _forgotten = crate::recurring_quota::test_zones::forget(&zone);
    let now = db_now(&f).await;
    assert_eq!(
        f.domain
            .shared_agent_serves_at(&assignment.id, &room, now)
            .await
            .unwrap(),
        (true, true)
    );
    // Its process goes silent, the time bound stops it, and the message is
    // given back: it waits for its computer.
    time_bound(&f, &issued).await;
    assert_eq!(released(&f, &first.id).await, 1);
    assert_eq!(recovered(&f, &lost).await.state, "start_committed");
    let reading = async || status_of(&f, &room, &f.outsider.p, "$calendar_given_back").await;
    assert_eq!(reading().await, json!(["pending", null, null, false]));
    // At the bound of that wait it ends, and its sender may send it again.
    let bound = issued.command.expires_at_ms + 30_000 + 180_000 + 180_000;
    f.domain.set_management_test_clock(bound).await.unwrap();
    f.domain.sweep_shared_attempt_timeouts().await.unwrap();
    f.domain.reset_management_test_clock().await.unwrap();
    assert_eq!(
        block_payload(&f, &lost.offer.demand_id).await.as_deref(),
        Some("\"retry_lapsed\"")
    );
    assert_eq!(
        reading().await,
        json!(["blocked", "head_changed", "retry_lapsed", true])
    );
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_message_given_back_waits_for_its_executor_a_bounded_time() {
    for comes_back in [false, true] {
        let (f, r, _admin, a, m) = Box::pin(setup()).await;
        let (d, _) = qualify(&f).await;
        let stopped = attempts::stop(&f, &d, 201).await;
        let event = format!("bounded_{comes_back}");
        retain(&f, &r, &m, &event).await;
        retain(&f, &r, &m, &format!("bounded_next_{comes_back}")).await;
        let (lost, issued, first, _) = given(&f, &m, &d, &stopped, true).await;
        if comes_back {
            // The cleanup ticket asked for below replaces this process's
            // result tickets, whose deletion PostgreSQL guards by its real
            // clock: they must have lapsed for real before the clock moves.
            wait_until(&f, tickets_end(&f, &issued.command.command_id).await).await;
        }
        // The process goes silent. The time bound stops it, and the message
        // is given back: it waits for the executor's evidence.
        let at = time_bound(&f, &issued).await;
        assert_eq!(released(&f, &first.id).await, 1);
        assert_eq!(
            fence_says(&fence_facts(&f, &issued.command.command_id).await),
            ("time_bound".into(), 1, 0)
        );
        assert_eq!(recovered(&f, &lost).await.state, "start_committed");
        assert_eq!(
            status_of(&f, &first.room_id, &f.outsider.p, &format!("${event}")).await,
            json!(["pending", null, null, false])
        );
        // Nothing has ended: no reader is offered to send it again, nor
        // told why not.
        for reader in [&f.outsider.p, &f.owner.p] {
            assert_eq!(
                sending_again(&f, &first.room_id, reader, &format!("${event}")).await,
                json!([false, null])
            );
        }
        if comes_back {
            // The executor comes back in time, proves the stop and starts the
            // retry.
            let cleanup = attempt_poll(&f).await;
            assert_eq!(cleanup.command.command_id, issued.command.command_id);
            let mut evidence = attempts::result(&issued, "stopped", 220);
            evidence.receipt.reason = Some(UNCERTAIN_TIMEOUT.into());
            evidence.token = cleanup.token;
            let reply = retry(&f, &lost, &issued, 1, evidence).await.unwrap();
            assert_eq!(reply.demand.state, "retry_offered");
            // Offered again, it reads as waiting: not as a message that
            // never began, and its sender is not offered to send it again.
            assert_eq!(
                status_of(&f, &first.room_id, &f.outsider.p, &format!("${event}")).await,
                json!(["pending", null, null, false])
            );
            assert_eq!(
                sending_again(&f, &first.room_id, &f.outsider.p, &format!("${event}")).await,
                json!([false, null])
            );
            let started = f
                .domain
                .start_shared_demand(
                    &f.owner.p,
                    &f.policy,
                    &lost.offer.demand_id,
                    after_stopped(
                        &reply.demand,
                        &issued,
                        &reply.acknowledgement.receipt_digest,
                        221,
                        1,
                    ),
                    &m.gateway,
                )
                .await
                .unwrap();
            assert!(started.execution_allowed);
            // So it reads once the retry has a process.
            assert_eq!(
                status_of(&f, &first.room_id, &f.outsider.p, &format!("${event}")).await,
                json!(["pending", null, null, false])
            );
        }
        // A grace later the wait is over, unless the retry has a process.
        f.domain
            .set_management_test_clock(at + 180_000)
            .await
            .unwrap();
        f.domain.sweep_shared_attempt_timeouts().await.unwrap();
        let after_wait = recovered(&f, &lost).await;
        if comes_back {
            assert_eq!(
                (after_wait.state.as_str(), after_wait.retry),
                ("start_committed", Some(1)),
                "a retry with a process is not lapsed"
            );
            assert_eq!(block_payload(&f, &lost.offer.demand_id).await, None);
            f.domain.reset_management_test_clock().await.unwrap();
            continue;
        }
        assert_eq!(after_wait.state, "head_changed");
        assert_eq!(
            block_payload(&f, &lost.offer.demand_id).await.as_deref(),
            Some("\"retry_lapsed\"")
        );
        // No turn began for it anywhere, and its sender can send it again.
        // The reason stays `head_changed`, as for any end of a waiting
        // message, and the end is the block's.
        assert_eq!(
            status_of(&f, &first.room_id, &f.outsider.p, &format!("${event}")).await,
            json!(["blocked", "head_changed", "retry_lapsed", true])
        );
        // Its sender is offered it, and nobody else is told anything.
        assert_eq!(
            sending_again(&f, &first.room_id, &f.outsider.p, &format!("${event}")).await,
            json!([true, null])
        );
        assert_eq!(
            sending_again(&f, &first.room_id, &f.owner.p, &format!("${event}")).await,
            json!([false, null])
        );
        f.domain.reset_management_test_clock().await.unwrap();
        assert_eq!(
            logged(&lost.offer.demand_id),
            vec![
                ("released".into(), None),
                ("ended".into(), Some("retry_lapsed".into()))
            ]
        );
        assert_eq!(
            next_offer(&f).await.offer.event_id,
            format!("$bounded_next_{comes_back}")
        );
        // Once only its Agent stands in the way, its sender is told why.
        f.domain
            .change_shared_run_control(
                &f.owner.p,
                &f.policy,
                &a.id,
                intake_tests::change("bounded_stop", 2, "paused"),
                &m.gateway,
            )
            .await
            .unwrap();
        assert_eq!(
            sending_again(&f, &first.room_id, &f.outsider.p, &format!("${event}")).await,
            json!([false, "agent_stopped"])
        );
        assert_eq!(
            sending_again(&f, &first.room_id, &f.owner.p, &format!("${event}")).await,
            json!([false, null])
        );
    }
}
/// Whether `reader` may send `event` in `room` again, and why not when only
/// its Agent stands in the way.
async fn sending_again(f: &Fixture, room: &str, reader: &Principal, event: &str) -> Value {
    let query = serde_json::from_value(json!({"roomId": room})).unwrap();
    let read = f.domain.shared_approvals(reader, query).await.unwrap();
    let row = read["executions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["eventId"] == event)
        .cloned()
        .unwrap_or_else(|| panic!("{event} is among the reader's newest messages"));
    json!([row["canSendAgain"], row["notOfferedBecause"]])
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_executor_that_does_not_take_messages_back_never_sees_one() {
    for asked in [false, true] {
        let (f, r, _admin, _a, m) = Box::pin(setup()).await;
        let (d, _) = qualify(&f).await;
        let stopped = attempts::stop(&f, &d, 201).await;
        let event = format!("downgraded_{asked}");
        retain(&f, &r, &m, &event).await;
        retain(&f, &r, &m, &format!("downgraded_next_{asked}")).await;
        let (lost, issued, first, _) = given(&f, &m, &d, &stopped, true).await;
        if asked {
            // The process ends and the executor asks for the retry.
            let evidence = attempts::result(&issued, "stopped", 220);
            let reply = retry(&f, &lost, &issued, 1, evidence).await.unwrap();
            assert_eq!(reply.demand.state, "retry_offered");
        } else {
            // The time bound stops the silent process: the message waits for
            // the executor that started it.
            time_bound(&f, &issued).await;
            f.domain.reset_management_test_clock().await.unwrap();
            let waiting = recovered(&f, &lost).await;
            assert_eq!(
                (waiting.state.as_str(), waiting.retry),
                ("start_committed", None)
            );
        }
        assert_eq!(released(&f, &first.id).await, 1);
        // That executor is replaced by one that runs retries but does not
        // take messages back (a downgrade): it reads the message as ended,
        // as before, and the queue moves on.
        let old = f
            .domain
            .recover_shared_demand(
                &f.owner.p,
                &lost.offer.demand_id,
                SharedDemandRecoverInput {
                    demand_digest: lost.demand_digest.clone(),
                    retries: true,
                    reoffers: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(old.state, "head_changed");
        assert_eq!(
            block_payload(&f, &lost.offer.demand_id).await.as_deref(),
            Some("\"reoffer_unsupported\"")
        );
        assert_eq!(
            status_of(&f, &first.room_id, &f.outsider.p, &format!("${event}")).await,
            json!(["blocked", "head_changed", "reoffer_unsupported", true])
        );
        assert_eq!(
            next_offer(&f).await.offer.event_id,
            format!("$downgraded_next_{asked}")
        );
    }
}

// Retry `n` of the message of `o` after `previous` ran and stopped (`stop`
// is its stop receipt's digest): the retry's process starts and reports, is
// given the message and acknowledges it. No turn has begun.
async fn rerun(
    f: &Fixture,
    m: &MatrixFixture,
    o: &SharedDemandStatus,
    previous: &SharedAttemptDelivery,
    stop: &str,
    n: i64,
    observed: i64,
) -> (SharedAttemptDelivery, SharedWorkItem, SharedWorkInput) {
    let started = f
        .domain
        .start_shared_demand(
            &f.owner.p,
            &f.policy,
            &o.offer.demand_id,
            after_stopped(o, previous, stop, observed, n),
            &m.gateway,
        )
        .await
        .unwrap();
    assert!(started.execution_allowed);
    let activity = record(
        f,
        &started,
        attempts::result(&started, "qualified", observed + 9),
    )
    .await
    .unwrap()
    .activity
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
        .unwrap();
    let input = SharedWorkInput {
        authority: activity.authority,
        work_id: work.id.clone(),
        work_digest: allocation_digest(&work).unwrap(),
    };
    f.domain
        .acknowledge_shared_work(&f.owner.p, &f.policy, input.clone(), &m.gateway)
        .await
        .unwrap();
    (started, work, input)
}
async fn count(f: &Fixture, query: &str, id: &str) -> i64 {
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query(query)
        .bind::<Text, _>(id)
        .get_result::<Count>(&mut db)
        .await
        .unwrap()
        .count
}
// Demands made for `event`.
async fn demands_for(f: &Fixture, event: &str) -> i64 {
    count(f, "SELECT count(*)::bigint AS count FROM hagency_agent_v1.management_shared_demands d JOIN hagency_agent_v1.management_shared_intake q ON q.id=d.intake_id WHERE q.event_id=$1", event).await
}
async fn retries_opened(f: &Fixture, demand: &str) -> i64 {
    count(f, "SELECT count(*)::bigint AS count FROM hagency_agent_v1.management_shared_demand_retries WHERE demand_id=$1", demand).await
}
async fn retry_opened_at(f: &Fixture, demand: &str) -> i64 {
    count(f, "SELECT created_at_ms AS count FROM hagency_agent_v1.management_shared_demand_retries WHERE demand_id=$1 AND retry=1", demand).await
}
async fn stop_receipts(f: &Fixture, runtime: &str) -> i64 {
    count(f, "SELECT count(*)::bigint AS count FROM hagency_agent_v1.management_shared_process_receipts WHERE runtime_id=$1 AND payload::jsonb->>'state'='stopped'", runtime).await
}
// The facts of the record of `runtime`'s fence.
async fn fence_facts(f: &Fixture, runtime: &str) -> Value {
    serde_json::from_str(
        &text(
            f,
            "SELECT facts AS value FROM hagency_agent_v1.management_shared_runtime_fences WHERE runtime_id=$1",
            runtime,
        )
        .await
        .expect("the fence is recorded"),
    )
    .unwrap()
}
fn fence_says(facts: &Value) -> (String, i64, i64) {
    (
        facts["stopSource"].as_str().unwrap().into(),
        facts["released"].as_i64().unwrap(),
        facts["releaseFailed"].as_i64().unwrap(),
    )
}
// What the service log says about `demand`: the kind and reason of each line.
fn logged(demand: &str) -> Vec<(String, Option<String>)> {
    crate::database::emitted(demand)
        .into_iter()
        .map(|n| (n.kind, n.reason))
        .collect()
}
async fn capabilities(f: &Fixture, m: &MatrixFixture) -> Vec<String> {
    let mut response = TestClient::get("https://example.test/hagency/api/v1/discovery")
        .add_header("host", "example.test", true)
        .send(&svc(f, m.gateway.clone()))
        .await;
    let value = response.take_json::<Value>().await.unwrap();
    value["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(String::from))
        .collect()
}
// The executor's declaration is trusted 300 s by the server's clock. Tests
// that move that clock further keep it current.
async fn keep_declared(f: &Fixture) {
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("UPDATE hagency_agent_v1.management_shared_executor_protocols SET expires_at_ms=expires_at_ms+3600000 WHERE device_id=$1")
        .bind::<Text, _>(f.owner.p.device_id.as_deref().unwrap())
        .execute(&mut db)
        .await
        .unwrap();
}
async fn poll_for(f: &Fixture, reoffers: bool) -> Option<SharedDemandStatus> {
    f.domain
        .poll_shared_demand(
            &f.owner.p,
            &f.policy,
            SharedDemandPollInput {
                after: None,
                retries: true,
                reoffers,
            },
        )
        .await
        .unwrap()
        .demand
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_next_message_waits_while_the_first_has_not_begun() {
    for says in [true, false] {
        let (f, r, _admin, _a, m) = Box::pin(setup()).await;
        let (d, _) = qualify(&f).await;
        let stopped = attempts::stop(&f, &d, 201).await;
        let first_event = format!("$waits_first_{says}");
        let next_event = format!("$waits_next_{says}");
        retain(&f, &r, &m, &first_event[1..]).await;
        retain(&f, &r, &m, &next_event[1..]).await;
        let (lost, issued, _first, _) = given(&f, &m, &d, &stopped, true).await;
        let polled = poll_for(&f, says).await;
        if !says {
            // An executor that does not take messages back is offered the
            // next message at once, as before: after the process that holds
            // the first one.
            let next = polled.expect("offered as before");
            assert_eq!(
                (
                    next.offer.event_id.as_str(),
                    next.offer.predecessor_command_id.as_str(),
                    next.state.as_str()
                ),
                (
                    next_event.as_str(),
                    issued.command.command_id.as_str(),
                    "offered"
                )
            );
            continue;
        }
        // While the first message waits for its turn in that process, the
        // next one is not offered, and no demand names that process.
        assert!(polled.is_none());
        assert_eq!(demands_for(&f, &next_event).await, 0);
        // The process ends before the turn. The first message is taken back
        // and runs first, in the next process.
        let reply = retry(
            &f,
            &lost,
            &issued,
            1,
            attempts::result(&issued, "stopped", 220),
        )
        .await
        .unwrap();
        assert_eq!(reply.demand.state, "retry_offered");
        assert_eq!(next_offer(&f).await.offer.demand_id, lost.offer.demand_id);
        assert_eq!(
            fence_says(&fence_facts(&f, &issued.command.command_id).await),
            ("computer".into(), 1, 0)
        );
        let (started, second, input) = rerun(
            &f,
            &m,
            &reply.demand,
            &issued,
            &reply.acknowledgement.receipt_digest,
            1,
            221,
        )
        .await;
        assert_eq!(second.event_id, first_event);
        // Given again, not begun: the next message still waits.
        assert!(poll_for(&f, true).await.is_none());
        assert_eq!(demands_for(&f, &next_event).await, 0);
        // The turn begins. Now the next message is offered, after the
        // process that runs the first one.
        f.domain
            .start_current_work(&f.owner.p, &f.policy, input, &m.gateway)
            .await
            .unwrap();
        let next = next_offer(&f).await;
        assert_eq!(
            (
                next.offer.event_id.as_str(),
                next.offer.predecessor_command_id.as_str(),
                next.state.as_str()
            ),
            (
                next_event.as_str(),
                started.command.command_id.as_str(),
                "offered"
            )
        );
        // That process ends, and the next message runs in the one after it.
        let ended = record(&f, &started, attempts::result(&started, "stopped", 240))
            .await
            .unwrap();
        let mut start = after(&next, &started, &ended.receipt_digest, &"d".repeat(64), 241);
        start.reoffers = true;
        let third = f
            .domain
            .start_shared_demand(
                &f.owner.p,
                &f.policy,
                &next.offer.demand_id,
                start,
                &m.gateway,
            )
            .await
            .unwrap();
        assert!(third.execution_allowed);
        let activity = record(&f, &third, attempts::result(&third, "qualified", 250))
            .await
            .unwrap()
            .activity
            .unwrap();
        let work = f
            .domain
            .poll_shared_work(&f.owner.p, &f.policy, activity.authority, &m.gateway)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(work.event_id, next_event);
    }
}

/// The hold does not ask whether the Agent serves: the release asks that at
/// the fence. An Agent that does not serve at the poll but serves again by
/// the fence has its first message given back, and the next one, held
/// meanwhile, runs after it instead of ending.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_next_message_is_held_while_its_agent_briefly_does_not_serve() {
    let (f, r, _admin, a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "brief_first").await;
    retain(&f, &r, &m, "brief_next").await;
    let (lost, issued, first, _) = given(&f, &m, &d, &stopped, true).await;
    // At the poll the Agent's membership of the room is not confirmed (as
    // the Matrix check records it), which the next message's own checks do
    // not read.
    let verified = text(
        &f,
        "SELECT state AS value FROM hagency_agent_v1.management_agent_matrix WHERE assignment_id=$1",
        &a.id,
    )
    .await
    .unwrap();
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("UPDATE hagency_agent_v1.management_agent_matrix SET state='waiting_native' WHERE assignment_id=$1")
        .bind::<Text, _>(&a.id)
        .execute(&mut db)
        .await
        .unwrap();
    assert!(!serves(&f, &a.id, &first.room_id).await.0);
    let early = poll_for(&f, true).await;
    // It is confirmed again before the process ends: the first message is
    // given back, and runs in the next process.
    sql_query(
        "UPDATE hagency_agent_v1.management_agent_matrix SET state=$2 WHERE assignment_id=$1",
    )
    .bind::<Text, _>(&a.id)
    .bind::<Text, _>(&verified)
    .execute(&mut db)
    .await
    .unwrap();
    assert_eq!(serves(&f, &a.id, &first.room_id).await, (true, true));
    let reply = retry(
        &f,
        &lost,
        &issued,
        1,
        attempts::result(&issued, "stopped", 220),
    )
    .await
    .unwrap();
    assert_eq!(reply.demand.state, "retry_offered");
    assert_eq!(released(&f, &first.id).await, 1);
    let (started, second, input) = rerun(
        &f,
        &m,
        &reply.demand,
        &issued,
        &reply.acknowledgement.receipt_digest,
        1,
        221,
    )
    .await;
    assert_eq!(second.event_id, "$brief_first");
    f.domain
        .start_current_work(&f.owner.p, &f.policy, input, &m.gateway)
        .await
        .unwrap();
    // The next message was not offered while the first one waited, so it
    // names the process that runs the first one, and is offered.
    if let Some(early) = early {
        // As the next poll finds it.
        poll_for(&f, true).await;
        panic!(
            "offered behind the process that ended, it ends {}",
            recovered(&f, &early).await.state
        );
    }
    let next = next_offer(&f).await;
    assert_eq!(
        (
            next.offer.event_id.as_str(),
            next.offer.predecessor_command_id.as_str(),
            next.state.as_str()
        ),
        (
            "$brief_next",
            started.command.command_id.as_str(),
            "offered"
        )
    );
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_message_given_back_waits_once_counted_from_its_first_process() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "counted_once").await;
    let (lost, issued, first, _) = given(&f, &m, &d, &stopped, true).await;
    // The first process ends before the turn; the message is taken back.
    let reply = retry(
        &f,
        &lost,
        &issued,
        1,
        attempts::result(&issued, "stopped", 220),
    )
    .await
    .unwrap();
    // Its retry runs in time, is given the message, and ends before its
    // turn too: taken back again.
    let (started, second, _) = rerun(
        &f,
        &m,
        &reply.demand,
        &issued,
        &reply.acknowledgement.receipt_digest,
        1,
        221,
    )
    .await;
    let again = retry(
        &f,
        &lost,
        &started,
        2,
        attempts::result(&started, "stopped", 240),
    )
    .await
    .unwrap();
    assert_eq!(
        (again.demand.state.as_str(), again.demand.retry),
        ("retry_offered", Some(2))
    );
    assert_eq!(
        (
            released(&f, &first.id).await,
            released(&f, &second.id).await
        ),
        (1, 1)
    );
    // One bound for the message: 180 s after the later of the end of its
    // first process's grace (the start window, the first lease and 180 s)
    // and the first request for a retry.
    let opened = retry_opened_at(&f, &lost.offer.demand_id).await;
    let bound = (issued.command.expires_at_ms + 30_000 + 180_000).max(opened) + 180_000;
    // Counted from the latest attempt, it would end later.
    assert!(bound < started.command.expires_at_ms + 30_000 + 180_000 + 180_000);
    keep_declared(&f).await;
    // Just before the bound the message still waits.
    f.domain.set_management_test_clock(bound - 1).await.unwrap();
    f.domain.sweep_shared_attempt_timeouts().await.unwrap();
    assert_eq!(recovered(&f, &lost).await.state, "retry_offered");
    assert_eq!(block_payload(&f, &lost.offer.demand_id).await, None);
    // At the bound no attempt starts for it any more, and it ends.
    f.domain.set_management_test_clock(bound).await.unwrap();
    assert!(conflict(
        f.domain
            .start_shared_demand(
                &f.owner.p,
                &f.policy,
                &lost.offer.demand_id,
                after_stopped(
                    &again.demand,
                    &started,
                    &again.acknowledgement.receipt_digest,
                    241,
                    2,
                ),
                &m.gateway,
            )
            .await,
        "shared_demand_not_current"
    ));
    f.domain.sweep_shared_attempt_timeouts().await.unwrap();
    assert_eq!(recovered(&f, &lost).await.state, "head_changed");
    assert_eq!(
        block_payload(&f, &lost.offer.demand_id).await.as_deref(),
        Some("\"retry_lapsed\"")
    );
    f.domain.reset_management_test_clock().await.unwrap();
    // The service log has a line for each release and one for the end.
    assert_eq!(
        logged(&lost.offer.demand_id),
        vec![
            ("released".into(), None),
            ("released".into(), None),
            ("ended".into(), Some("retry_lapsed".into()))
        ]
    );
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_reoffer_switched_off_keeps_v1_retries_and_ends_messages_given_back() {
    let (mut f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "off_given_back").await;
    retain(&f, &r, &m, "off_kept").await;
    retain(&f, &r, &m, "off_retried").await;
    let on = capabilities(&f, &m).await;
    assert!(on.iter().any(|c| c == "shared-demand-retry-v1"));
    assert!(on.iter().any(|c| c == "shared-demand-retry-v2"));
    let (lost, issued, first, _) = given(&f, &m, &d, &stopped, true).await;
    // While it is on, the process ends before its turn and the message is
    // taken back.
    let reply = retry(
        &f,
        &lost,
        &issued,
        1,
        attempts::result(&issued, "stopped", 220),
    )
    .await
    .unwrap();
    assert_eq!(reply.demand.state, "retry_offered");
    assert_eq!(released(&f, &first.id).await, 1);
    // The operator switches it off; demand retries stay.
    f.policy = f.policy.clone().with_shared_demand_reoffers(false);
    let off = capabilities(&f, &m).await;
    assert!(off.iter().any(|c| c == "shared-demand-retry-v1"));
    assert!(!off.iter().any(|c| c == "shared-demand-retry-v2"));
    // The message taken back ends at its bound, visibly.
    let bound = (issued.command.expires_at_ms + 30_000 + 180_000)
        .max(retry_opened_at(&f, &lost.offer.demand_id).await)
        + 180_000;
    f.domain.set_management_test_clock(bound).await.unwrap();
    f.domain.sweep_shared_attempt_timeouts().await.unwrap();
    f.domain.reset_management_test_clock().await.unwrap();
    assert_eq!(recovered(&f, &lost).await.state, "head_changed");
    assert_eq!(
        block_payload(&f, &lost.offer.demand_id).await.as_deref(),
        Some("\"retry_lapsed\"")
    );
    assert_eq!(
        status_of(&f, &first.room_id, &f.outsider.p, "$off_given_back").await,
        json!(["blocked", "head_changed", "retry_lapsed", true])
    );
    // A start that says it takes messages back is kept as before: its
    // process ends before the turn, the retry route refuses its stop, and
    // nothing is given back.
    let kept = next_offer(&f).await;
    assert_eq!(kept.offer.event_id, "$off_kept");
    let mut start = after(
        &kept,
        &issued,
        &reply.acknowledgement.receipt_digest,
        &"d".repeat(64),
        221,
    );
    start.reoffers = true;
    let next = f
        .domain
        .start_shared_demand(
            &f.owner.p,
            &f.policy,
            &kept.offer.demand_id,
            start,
            &m.gateway,
        )
        .await
        .unwrap();
    let activity = record(&f, &next, attempts::result(&next, "qualified", 230))
        .await
        .unwrap()
        .activity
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
        .unwrap();
    f.domain
        .acknowledge_shared_work(
            &f.owner.p,
            &f.policy,
            SharedWorkInput {
                authority: activity.authority,
                work_id: work.id.clone(),
                work_digest: allocation_digest(&work).unwrap(),
            },
            &m.gateway,
        )
        .await
        .unwrap();
    let evidence = attempts::result(&next, "stopped", 240);
    assert!(matches!(
        retry(&f, &kept, &next, 1, evidence.clone()).await,
        Err(crate::Error::Invalid("invalid_shared_demand_retry"))
    ));
    assert_eq!(stop_receipts(&f, &next.command.command_id).await, 0);
    let ended = record(&f, &next, evidence).await.unwrap();
    assert_eq!(released(&f, &work.id).await, 0);
    assert_eq!(work_state(&f, &work.id).await, "cancelled");
    assert_eq!(
        fence_says(&fence_facts(&f, &next.command.command_id).await),
        ("computer".into(), 0, 0)
    );
    assert_eq!(
        status_of(&f, &first.room_id, &f.outsider.p, "$off_kept").await,
        json!(["cancelled", "never_started", "never_started", true])
    );
    // A start that never happened is still run again.
    let lost = next_offer(&f).await;
    assert_eq!(lost.offer.event_id, "$off_retried");
    let issued = start_lapsed(
        &f,
        &m,
        &lost,
        after(&lost, &next, &ended.receipt_digest, &"d".repeat(64), 241),
    )
    .await;
    let reply = retry(&f, &lost, &issued, 1, unstarted(&f, &issued, 250).await)
        .await
        .unwrap();
    assert_eq!(
        (reply.demand.state.as_str(), reply.demand.retry),
        ("retry_offered", Some(1))
    );
}

/// Which write comes upon a message given back first, once a budget was
/// applied to its Agent.
#[derive(Clone, Copy, Debug)]
enum FirstWrite {
    /// The budget's queue.
    Queue,
    /// Its executor's request for the retry.
    Retry,
    /// The sweep, once its wait for its executor is over.
    Bound,
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_budget_applied_after_a_release_opens_no_retry_and_the_message_ends() {
    for first_write in [FirstWrite::Queue, FirstWrite::Retry, FirstWrite::Bound] {
        let (mut f, r, admin, _a, m) = Box::pin(setup()).await;
        f.policy = f
            .policy
            .clone()
            .with_agent_budget_deltas(true)
            .with_shared_budget_execution(true);
        let (d, _) = qualify(&f).await;
        let stopped = attempts::stop(&f, &d, 201).await;
        let event = format!("budget_after_release_{first_write:?}").to_lowercase();
        retain(&f, &r, &m, &event).await;
        retain(&f, &r, &m, &format!("{event}_next")).await;
        let (lost, issued, first, _) = given(&f, &m, &d, &stopped, true).await;
        let demand = lost.offer.demand_id.clone();
        // The process ends before its turn and its executor reports it; the
        // message is taken back.
        let evidence = attempts::result(&issued, "stopped", 220);
        record(&f, &issued, evidence.clone()).await.unwrap();
        assert_eq!(released(&f, &first.id).await, 1);
        // A budget change is applied to the Agent before the executor asks
        // for the retry. From then on the message reads as ended, as every
        // message the earlier protocol had started when the budget was
        // applied, and it keeps that one reading whichever write records it.
        budget_tests::apply_delta(&f, &r, &admin, 25, 230).await;
        let ended = json!(["blocked", "head_changed", "budget_applied", true]);
        let reading =
            async || status_of(&f, &first.room_id, &f.outsider.p, &format!("${event}")).await;
        assert_eq!(reading().await, ended);
        assert_eq!(intake_of(&f, &demand).await, "pending/");
        // The budget's queue does not wait behind it: it offers the next
        // message.
        let queue = async || {
            let offered = f
                .domain
                .poll_shared_budget_demand(&f.owner.p, &f.policy, ExecutorPollInput::default())
                .await
                .unwrap()
                .demand
                .expect("the next message is offered");
            assert_eq!(offered.offer.event_id, format!("${event}_next"));
            assert_eq!(reading().await, ended);
        };
        // Its executor asks for the retry: the stop is already recorded, no
        // retry is opened, and it reads the queue's end (`blocked`).
        let ask = async || {
            let reply = retry(&f, &lost, &issued, 1, evidence.clone())
                .await
                .unwrap();
            assert_eq!(
                (reply.demand.state.as_str(), reply.demand.retry),
                ("blocked", None),
                "{first_write:?}"
            );
            assert_eq!(retries_opened(&f, &demand).await, 0);
            assert!(conflict(
                f.domain
                    .start_shared_demand(
                        &f.owner.p,
                        &f.policy,
                        &demand,
                        after_stopped(
                            &reply.demand,
                            &issued,
                            &reply.acknowledgement.receipt_digest,
                            221,
                            1
                        ),
                        &m.gateway,
                    )
                    .await,
                "shared_budget_execution_required"
            ));
            assert_eq!(reading().await, ended);
        };
        // Its wait for its executor is over at its bound.
        let bound = issued.command.expires_at_ms + 30_000 + 180_000 + 180_000;
        let sweep = async |at: i64| {
            f.domain.set_management_test_clock(at).await.unwrap();
            f.domain.sweep_shared_attempt_timeouts().await.unwrap();
            f.domain.reset_management_test_clock().await.unwrap();
        };
        // Whichever write comes upon it first records the queue's end, on
        // the message and in the queue's own record: each applies the ends
        // a poll would record before anything else (`intake::expire`).
        match first_write {
            FirstWrite::Queue => queue().await,
            FirstWrite::Retry => ask().await,
            FirstWrite::Bound => {
                sweep(bound - 1).await;
                assert_eq!(intake_of(&f, &demand).await, "pending/");
                sweep(bound).await;
            }
        }
        assert_eq!(
            intake_of(&f, &demand).await,
            "blocked/head_changed",
            "{first_write:?}"
        );
        // The later ones leave it as it is: the bound's sweep records
        // nothing over it, and the next message is offered.
        match first_write {
            FirstWrite::Queue => ask().await,
            FirstWrite::Retry => queue().await,
            FirstWrite::Bound => {
                ask().await;
                queue().await;
            }
        }
        sweep(bound).await;
        assert_eq!(intake_of(&f, &demand).await, "blocked/head_changed");
        // Its executor reads the queue's end as the message's state
        // (`blocked`); no block is written.
        assert_eq!(recovered(&f, &lost).await.state, "blocked");
        assert_eq!(block_payload(&f, &demand).await, None, "{first_write:?}");
        assert_eq!(reading().await, ended);
        // Logged once, the same way, whichever came first.
        assert_eq!(
            logged(&demand),
            vec![
                ("released".into(), None),
                ("ended".into(), Some("budget_applied".into())),
            ],
            "{first_write:?}"
        );
    }
}

/// Main's `a_stop_keeps_the_end_an_applied_budget_gave_a_started_message`
/// for a message given back: a budget applied after the release ends it
/// (`head_changed`, read with the `endReason` `budget_applied`), and its
/// status reads that end before the budget poll has recorded it. A stop
/// keeps that end: it records it first, as the poll would, in the budget
/// queue's record as well, and logs it once, as the poll does.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_stop_keeps_the_end_an_applied_budget_gave_a_message_given_back() {
    let (mut f, r, admin, a, m) = Box::pin(setup()).await;
    f.policy = f
        .policy
        .clone()
        .with_agent_budget_deltas(true)
        .with_shared_budget_execution(true);
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "given_back_retired").await;
    let (lost, issued, first, _) = given(&f, &m, &d, &stopped, true).await;
    let demand = lost.offer.demand_id.clone();
    record(&f, &issued, attempts::result(&issued, "stopped", 220))
        .await
        .unwrap();
    assert_eq!(released(&f, &first.id).await, 1);
    budget_tests::apply_delta(&f, &r, &admin, 25, 230).await;
    // Its state, reason and end, as its sender reads them.
    let end = async || {
        let read = status_of(&f, &first.room_id, &f.outsider.p, "$given_back_retired").await;
        json!([read[0], read[1], read[2]])
    };
    let retired = json!(["blocked", "head_changed", "budget_applied"]);
    // Read before any budget poll: ended, and not yet recorded.
    assert_eq!(end().await, retired);
    assert_eq!(intake_of(&f, &demand).await, "pending/");
    assert_eq!(logged(&demand), vec![("released".into(), None)]);
    let revision = f
        .domain
        .shared_run_control(&f.owner.p, &a.id)
        .await
        .unwrap()
        .revision;
    f.domain
        .change_shared_run_control(
            &f.owner.p,
            &f.policy,
            &a.id,
            intake_tests::change("stop_given_back_retired", revision, "paused"),
            &m.gateway,
        )
        .await
        .unwrap();
    assert_eq!(end().await, retired, "the end read before the stop");
    assert_eq!(intake_of(&f, &demand).await, "blocked/head_changed");
    assert_eq!(
        text(
            &f,
            "SELECT coalesce(string_agg(reason,','),'') AS value FROM hagency_agent_v1.management_shared_budget_demand_terminals WHERE demand_id=$1",
            &demand,
        )
        .await
        .as_deref(),
        Some("head_changed")
    );
    // Logged once, as the budget poll logs it, and nothing is retried.
    assert_eq!(
        logged(&demand),
        vec![
            ("released".into(), None),
            ("ended".into(), Some("budget_applied".into())),
        ]
    );
    assert_eq!(recovered(&f, &lost).await.state, "blocked");
    assert_eq!(retries_opened(&f, &demand).await, 0);
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_period_turn_ends_a_message_given_back() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "period_given_back").await;
    let (lost, issued, first, _) = given(&f, &m, &d, &stopped, true).await;
    let reply = retry(
        &f,
        &lost,
        &issued,
        1,
        attempts::result(&issued, "stopped", 220),
    )
    .await
    .unwrap();
    assert_eq!(reply.demand.state, "retry_offered");
    assert_eq!(released(&f, &first.id).await, 1);
    // The Agent's allowance runs by day, and the day turns while the
    // message waits to run again. It is a day in the zone whose midnight is
    // the first whole hour (UTC) at least four minutes away: a day in UTC
    // can end past the month the fixture's grant runs for, where the Agent
    // no longer serves, and this one does only in a month's last hour.
    let (calendar, midnight) = day_ending_soon(db_now(&f).await);
    let period = calendar.period_at(db_now(&f).await as u64).unwrap();
    assert_eq!(period.end_ms as i64, midnight, "{calendar:?}");
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("INSERT INTO hagency_agent_v1.management_agent_recurring_terms(request_id,calendar,renewal_mode) VALUES($1,$2,'owner')")
        .bind::<Text, _>(&r.id)
        .bind::<Text, _>(serde_json::to_string(&calendar).unwrap())
        .execute(&mut db)
        .await
        .unwrap();
    f.domain
        .set_management_test_clock(period.end_ms as i64 + 1_000)
        .await
        .unwrap();
    // It ends with its period, as every message of that period does.
    assert_eq!(recovered(&f, &lost).await.state, "expired");
    // Not by its wait, which is over too: the sweep finds nothing left to
    // end.
    f.domain.sweep_shared_attempt_timeouts().await.unwrap();
    f.domain.reset_management_test_clock().await.unwrap();
    assert_eq!(block_payload(&f, &lost.offer.demand_id).await, None);
    // Its end is recorded, and read on the real clock, inside the month, it
    // can be sent again.
    assert_eq!(
        status_of(&f, &first.room_id, &f.outsider.p, "$period_given_back").await,
        json!(["expired", "event_expired", "event_expired", true])
    );
}
/// A daily calendar whose day ends at the first whole hour (UTC) at least
/// four minutes after `now`, in the zone of fixed offset whose midnight that
/// is; and that moment.
fn day_ending_soon(now: i64) -> (crate::recurring_quota::Calendar, i64) {
    const HOUR: i64 = 3_600_000;
    let midnight = (now + 240_000).div_euclid(HOUR) * HOUR + HOUR;
    // A zone `ahead` hours ahead of UTC has its midnight at UTC hour
    // 24 - `ahead`; the `Etc/GMT` names count the other way.
    let ahead = match (24 - midnight.rem_euclid(24 * HOUR) / HOUR) % 24 {
        a if a > 12 => a - 24,
        a => a,
    };
    let time_zone = match ahead {
        0 => "Etc/GMT".to_owned(),
        a if a > 0 => format!("Etc/GMT-{a}"),
        a => format!("Etc/GMT+{}", -a),
    };
    let calendar = crate::recurring_quota::Calendar {
        cadence: crate::recurring_quota::Cadence::Daily,
        time_zone,
    };
    (calendar, midnight)
}

/// Sets the end of the 24 hours of `demand`'s message just before now, as if
/// it had arrived a day ago (the intake's guard is set aside for that).
async fn day_over(f: &Fixture, demand: &str) {
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(&format!(
        "ALTER TABLE hagency_agent_v1.management_shared_intake DISABLE TRIGGER USER;\
         UPDATE hagency_agent_v1.management_shared_intake q \
          SET expires_at_ms=(extract(epoch from clock_timestamp())*1000)::bigint-1 \
          FROM hagency_agent_v1.management_shared_demands d WHERE d.intake_id=q.id AND d.id='{demand}';\
         ALTER TABLE hagency_agent_v1.management_shared_intake ENABLE TRIGGER USER"
    ))
    .await
    .unwrap();
}
/// The state and reason the intake of `demand`'s message holds.
async fn intake_of(f: &Fixture, demand: &str) -> String {
    text(
        f,
        "SELECT q.state||'/'||coalesce(q.reason,'') AS value FROM hagency_agent_v1.management_shared_intake q JOIN hagency_agent_v1.management_shared_demands d ON d.intake_id=q.id WHERE d.id=$1",
        demand,
    )
    .await
    .unwrap()
}
/// When the 24 hours of a message taken back are over.
#[derive(Clone, Copy, Debug)]
enum DayEnds {
    /// Before its process was fenced.
    BeforeTheFence,
    /// By the time its wait for its executor is over.
    WithTheWait,
    /// After its wait for its executor ended it.
    AfterTheWait,
}

/// A message taken back keeps its 24 hours, counted from its arrival: its
/// time ends it as it ends any waiting message (`event_expired`), also when
/// it was over before the fence took the message back, and also when its
/// wait for its executor is over by then. Every write that would end that
/// wait applies the message's time limits first, and a message whose time is
/// over is given no retry. A message has one end, its first: one that its
/// wait ended keeps that end once its 24 hours are over. Only an end of the
/// wait is logged as the end of a message taken back.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_message_taken_back_keeps_its_day_and_its_first_end() {
    for case in [
        DayEnds::BeforeTheFence,
        DayEnds::WithTheWait,
        DayEnds::AfterTheWait,
    ] {
        let (f, r, _admin, _a, m) = Box::pin(setup()).await;
        let (d, _) = qualify(&f).await;
        let stopped = attempts::stop(&f, &d, 201).await;
        let event = format!("day_{case:?}");
        retain(&f, &r, &m, &event).await;
        let (lost, issued, first, _) = given(&f, &m, &d, &stopped, true).await;
        let demand = lost.offer.demand_id.clone();
        if let DayEnds::BeforeTheFence = case {
            // Its executor reports that the process stopped before its turn
            // and asks for the retry. The fence takes the message back, and
            // its time ends it there: no retry is opened.
            day_over(&f, &demand).await;
            let reply = retry(
                &f,
                &lost,
                &issued,
                1,
                attempts::result(&issued, "stopped", 220),
            )
            .await
            .unwrap();
            assert_eq!(
                (reply.demand.state.as_str(), reply.demand.retry),
                ("expired", None)
            );
        } else {
            // The process goes silent, and the time bound stops it: the
            // message is taken back and waits for its executor's evidence.
            time_bound(&f, &issued).await;
        }
        assert_eq!(released(&f, &first.id).await, 1, "{case:?}");
        // Past every bound of its wait, with its 24 hours not yet over.
        let late = db_now(&f).await + 3_600_000;
        if let DayEnds::AfterTheWait = case {
            f.domain.set_management_test_clock(late).await.unwrap();
            f.domain.sweep_shared_attempt_timeouts().await.unwrap();
            assert_eq!(
                block_payload(&f, &demand).await.as_deref(),
                Some("\"retry_lapsed\"")
            );
            f.domain.reset_management_test_clock().await.unwrap();
        }
        if let DayEnds::WithTheWait | DayEnds::AfterTheWait = case {
            day_over(&f, &demand).await;
        }
        f.domain.set_management_test_clock(late).await.unwrap();
        f.domain.sweep_shared_attempt_timeouts().await.unwrap();
        let read = recovered(&f, &lost).await;
        f.domain.reset_management_test_clock().await.unwrap();
        let (state, intake, block, status, log) = match case {
            DayEnds::AfterTheWait => (
                "head_changed",
                "blocked/head_changed",
                Some("\"retry_lapsed\""),
                json!(["blocked", "head_changed", "retry_lapsed", true]),
                vec![
                    ("released".into(), None),
                    ("ended".into(), Some("retry_lapsed".into())),
                ],
            ),
            _ => (
                "expired",
                "expired/event_expired",
                None,
                json!(["expired", "event_expired", "event_expired", true]),
                vec![("released".into(), None)],
            ),
        };
        assert_eq!((read.state.as_str(), read.retry), (state, None), "{case:?}");
        assert_eq!(intake_of(&f, &demand).await, intake, "{case:?}");
        assert_eq!(
            block_payload(&f, &demand).await.as_deref(),
            block,
            "{case:?}"
        );
        assert_eq!(retries_opened(&f, &demand).await, 0, "{case:?}");
        assert_eq!(
            status_of(&f, &first.room_id, &f.outsider.p, &format!("${event}")).await,
            status,
            "{case:?}"
        );
        assert_eq!(work_items(&f, &format!("${event}")).await, 1, "{case:?}");
        assert_eq!(logged(&demand), log, "{case:?}");
    }
}

/// Work given to the process of a retry of a message taken back is made at
/// the message's arrival, so its 24 hours hold there too: the work poll gives
/// it up once they are over, and the message reads as expired, once. When
/// that process ends later without its turn, nothing is taken back again (the
/// work has ended), no retry is opened, and the next message is offered.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_work_of_a_retry_given_up_at_its_day_is_not_taken_back_again() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "day_retried").await;
    retain(&f, &r, &m, "day_retried_next").await;
    let (lost, issued, first, _) = given(&f, &m, &d, &stopped, true).await;
    let event = "$day_retried";
    let reply = retry(
        &f,
        &lost,
        &issued,
        1,
        attempts::result(&issued, "stopped", 220),
    )
    .await
    .unwrap();
    assert_eq!(reply.demand.state, "retry_offered");
    assert_eq!(released(&f, &first.id).await, 1);
    let started = f
        .domain
        .start_shared_demand(
            &f.owner.p,
            &f.policy,
            &lost.offer.demand_id,
            after_stopped(
                &reply.demand,
                &issued,
                &reply.acknowledgement.receipt_digest,
                221,
                1,
            ),
            &m.gateway,
        )
        .await
        .unwrap();
    let activity = record(&f, &started, attempts::result(&started, "qualified", 230))
        .await
        .unwrap()
        .activity
        .unwrap();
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
    let second = poll().await.expect("the retry is given the message");
    assert_eq!(
        (second.event_id.as_str(), second.created_at_ms),
        (event, lost.offer.received_at_ms),
        "made at the message's arrival"
    );
    f.domain
        .acknowledge_shared_work(
            &f.owner.p,
            &f.policy,
            SharedWorkInput {
                authority: activity.authority.clone(),
                work_id: second.id.clone(),
                work_digest: allocation_digest(&second).unwrap(),
            },
            &m.gateway,
        )
        .await
        .unwrap();
    // The message's 24 hours are over (its work's arrival is moved back a
    // day) while the retry's process lives on without beginning it.
    let now = db_now(&f).await;
    f.domain.set_management_test_clock(now).await.unwrap();
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(&format!(
        "ALTER TABLE hagency_agent_v1.management_shared_work DISABLE TRIGGER USER;\
         UPDATE hagency_agent_v1.management_shared_work SET created_at_ms={at} WHERE id='{id}';\
         ALTER TABLE hagency_agent_v1.management_shared_work ENABLE TRIGGER USER",
        at = now - 86_400_000 - 1,
        id = second.id
    ))
    .await
    .unwrap();
    assert!(poll().await.is_none(), "given up");
    let expiries = async || {
        count(
            &f,
            "SELECT count(*)::bigint AS count FROM hagency_agent_v1.management_shared_work_expiries WHERE work_id=$1",
            &second.id,
        )
        .await
    };
    assert_eq!(expiries().await, 1);
    let expired = json!(["expired", "event_expired", "event_expired", true]);
    assert_eq!(
        status_of(&f, &first.room_id, &f.outsider.p, event).await,
        expired
    );
    // The process ends before its turn and its executor asks for a retry:
    // the work has ended, so nothing is taken back and no retry is opened.
    let again = retry(
        &f,
        &lost,
        &started,
        2,
        attempts::result(&started, "stopped", 240),
    )
    .await
    .unwrap();
    assert_eq!(
        (again.demand.state.as_str(), again.demand.retry),
        ("bound", Some(1))
    );
    assert_eq!(
        fence_says(&fence_facts(&f, &started.command.command_id).await),
        ("computer".into(), 0, 0)
    );
    assert_eq!(released(&f, &second.id).await, 0);
    assert_eq!(work_state(&f, &second.id).await, "cancelled");
    assert_eq!(retries_opened(&f, &lost.offer.demand_id).await, 1);
    assert_eq!(expiries().await, 1);
    assert_eq!(
        status_of(&f, &first.room_id, &f.outsider.p, event).await,
        expired
    );
    assert_eq!(
        next_offer(&f).await.offer.event_id,
        "$day_retried_next",
        "the queue moves on"
    );
    f.domain.reset_management_test_clock().await.unwrap();
    assert_eq!(work_items(&f, event).await, 2);
    assert_eq!(
        logged(&lost.offer.demand_id),
        vec![("released".into(), None)]
    );
}

/// A message taken back that waits for its executor ends at once when its
/// reservation is fenced for good, as every waiting message does (migration
/// 2026-11-29-000162), and keeps that end: its wait for its executor, over
/// later, records nothing over it, and no process is given it again. Its
/// sender reads that no reservation of the Agent is left that a copy could
/// reach (`agent_retired`); nobody else is told. No end of it is logged, as
/// for a message taken back that is stopped or expires.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_message_taken_back_ends_with_its_fenced_reservation() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "fenced_taken_back").await;
    let event = "$fenced_taken_back";
    let (lost, issued, first, _) = given(&f, &m, &d, &stopped, true).await;
    let demand = lost.offer.demand_id.clone();
    let at = time_bound(&f, &issued).await;
    assert_eq!(released(&f, &first.id).await, 1);
    assert_eq!(recovered(&f, &lost).await.state, "start_committed");
    f.domain.reset_management_test_clock().await.unwrap();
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
                command_id: "taken_back_cancel".into(),
                expected_revision: current.revision,
            },
        )
        .await
        .unwrap();
    let fenced = "blocked/assignment_authority_changed";
    assert_eq!(intake_of(&f, &demand).await, fenced);
    // Its wait for its executor is over later: nothing is recorded over the
    // fence's end.
    f.domain
        .set_management_test_clock(at + 3_600_000)
        .await
        .unwrap();
    f.domain.sweep_shared_attempt_timeouts().await.unwrap();
    f.domain.reset_management_test_clock().await.unwrap();
    assert_eq!(block_payload(&f, &demand).await, None);
    assert_eq!(intake_of(&f, &demand).await, fenced);
    assert_eq!(
        status_of(&f, &first.room_id, &f.outsider.p, event).await,
        json!([
            "blocked",
            "assignment_authority_changed",
            "assignment_authority_changed",
            false
        ])
    );
    assert_eq!(
        sending_again(&f, &first.room_id, &f.outsider.p, event).await,
        json!([false, "agent_retired"])
    );
    assert_eq!(
        sending_again(&f, &first.room_id, &f.owner.p, event).await,
        json!([false, null])
    );
    assert_eq!(work_items(&f, event).await, 1);
    assert_eq!(logged(&demand), vec![("released".into(), None)]);
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_message_taken_back_after_each_stop_ends_at_the_retry_cap() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "capped").await;
    retain(&f, &r, &m, "capped_next").await;
    let (lost, mut previous, first, _) = given(&f, &m, &d, &stopped, true).await;
    let mut work = vec![first];
    let mut stop = 220;
    // The first attempt and three more, each ending before its turn.
    for n in 1..=3 {
        let reply = retry(
            &f,
            &lost,
            &previous,
            n,
            attempts::result(&previous, "stopped", stop),
        )
        .await
        .unwrap();
        assert_eq!(
            (reply.demand.state.as_str(), reply.demand.retry),
            ("retry_offered", Some(n)),
            "retry {n}"
        );
        let (started, given, _) = rerun(
            &f,
            &m,
            &reply.demand,
            &previous,
            &reply.acknowledgement.receipt_digest,
            n,
            stop + 1,
        )
        .await;
        assert_eq!(given.event_id, "$capped");
        previous = started;
        work.push(given);
        stop += 20;
    }
    // The fourth stop ends the message: no fifth attempt.
    let reply = retry(
        &f,
        &lost,
        &previous,
        4,
        attempts::result(&previous, "stopped", stop),
    )
    .await
    .unwrap();
    assert_eq!(reply.demand.state, "head_changed");
    assert_eq!(
        block_payload(&f, &lost.offer.demand_id).await.as_deref(),
        Some("\"retry_exhausted\"")
    );
    assert_eq!(retries_opened(&f, &lost.offer.demand_id).await, 3);
    for w in &work {
        assert_eq!(released(&f, &w.id).await, 1);
    }
    assert_eq!(work_items(&f, "$capped").await, 4);
    assert_eq!(
        status_of(&f, &work[0].room_id, &f.outsider.p, "$capped").await,
        json!(["blocked", "head_changed", "retry_exhausted", true])
    );
    assert_eq!(next_offer(&f).await.offer.event_id, "$capped_next");
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_demand_v2_stop_after_the_turn_began_is_recorded_and_offers_nothing_again() {
    let (f, r, _admin, _a, m) = Box::pin(setup()).await;
    let (d, _) = qualify(&f).await;
    let stopped = attempts::stop(&f, &d, 201).await;
    retain(&f, &r, &m, "began_then_stopped").await;
    let (lost, issued, first, input) = given(&f, &m, &d, &stopped, true).await;
    f.domain
        .start_current_work(&f.owner.p, &f.policy, input, &m.gateway)
        .await
        .unwrap();
    // The process stops after its turn began, and its executor asks for a
    // retry with the stop: the stop is recorded, nothing is offered again.
    let evidence = attempts::result(&issued, "stopped", 220);
    let reply = retry(&f, &lost, &issued, 1, evidence.clone())
        .await
        .unwrap();
    assert_eq!(reply.acknowledgement.state, "stopped");
    assert_eq!(
        (reply.demand.state.as_str(), reply.demand.retry),
        ("bound", None)
    );
    assert_eq!(
        runtime_state(&f, &issued.command.command_id).await,
        ("stopped".into(), true)
    );
    assert_eq!(stop_receipts(&f, &issued.command.command_id).await, 1);
    assert_eq!(retries_opened(&f, &lost.offer.demand_id).await, 0);
    assert_eq!(released(&f, &first.id).await, 0);
    assert_eq!(work_items(&f, "$began_then_stopped").await, 1);
    assert_eq!(
        fence_says(&fence_facts(&f, &issued.command.command_id).await),
        ("computer".into(), 0, 0)
    );
    // A lost reply is replayed exactly.
    let again = retry(&f, &lost, &issued, 1, evidence).await.unwrap();
    assert_eq!(
        serde_json::to_value(&again).unwrap(),
        serde_json::to_value(&reply).unwrap()
    );
    assert!(logged(&lost.offer.demand_id).is_empty());
}
