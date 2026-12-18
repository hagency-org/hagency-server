use super::*;
#[path = "management_shared_attempt_tests.rs"]
mod attempts;
#[path = "management_shared_budget_tests.rs"]
mod budget_tests;
#[path = "management_shared_context_tests.rs"]
mod context_tests;
#[path = "management_shared_work_tests.rs"]
mod work;
use crate::management_shared_execution_types::*;
#[path = "management_shared_activity_tests.rs"]
mod activity_tests;
#[path = "management_shared_demand_tests.rs"]
mod demand_tests;
#[path = "management_shared_intake_tests.rs"]
mod intake_tests;
#[path = "management_shared_protocol_tests.rs"]
mod protocol_tests;
#[path = "management_shared_ticket_tests.rs"]
mod ticket_tests;

fn recurring_fixture_calendar(
    now: u64,
) -> (
    crate::recurring_quota::Calendar,
    crate::recurring_quota::Period,
) {
    let mut calendar = crate::recurring_quota::Calendar {
        cadence: crate::recurring_quota::Cadence::Daily,
        time_zone: "America/Los_Angeles".into(),
    };
    let mut period = calendar.period_at(now).unwrap();
    // Some integration tests wait for a real 30-second execution ticket. Do
    // not let their fixture's daily grant expire during that wait at midnight.
    if period.end_ms.saturating_sub(now) < 120_000 {
        calendar.time_zone = "UTC".into();
        period = calendar.period_at(now).unwrap();
    }
    (calendar, period)
}

#[test]
fn recurring_fixture_grant_survives_ticket_expiry_near_midnight() {
    let now = chrono::DateTime::parse_from_rfc3339("2026-11-13T07:59:45Z")
        .unwrap()
        .timestamp_millis() as u64;
    let (calendar, period) = recurring_fixture_calendar(now);
    assert_eq!(calendar.time_zone, "UTC");
    assert!(period.end_ms - now > 120_000);
}

async fn prepared_pool(
    durable: bool,
) -> (
    Fixture,
    crate::management_pool_types::PoolAgentRequest,
    PendingManagedAssignment,
    MatrixFixture,
) {
    prepared_pool_calendar(durable, false).await
}
async fn prepared_pool_calendar(
    durable: bool,
    recurring: bool,
) -> (
    Fixture,
    crate::management_pool_types::PoolAgentRequest,
    PendingManagedAssignment,
    MatrixFixture,
) {
    prepared_pool_limits(durable, recurring, None).await
}
async fn prepared_pool_limits(
    durable: bool,
    recurring: bool,
    cap: Option<i64>,
) -> (
    Fixture,
    crate::management_pool_types::PoolAgentRequest,
    PendingManagedAssignment,
    MatrixFixture,
) {
    prepared_pool_terms(durable, recurring, cap, false).await
}
/// `pool_policy`: a V6 grant, where the renewal policy belongs to the pool and
/// the Agent request names none.
async fn prepared_pool_terms(
    durable: bool,
    recurring: bool,
    cap: Option<i64>,
    pool_policy: bool,
) -> (
    Fixture,
    crate::management_pool_types::PoolAgentRequest,
    PendingManagedAssignment,
    MatrixFixture,
) {
    let (f, request, assignment, matrix, _) =
        Box::pin(prepared_pool_parts(durable, recurring, cap, pool_policy)).await;
    (f, request, assignment, matrix)
}
/// The same, with the admitted pool and, for `recurring`, the grant its
/// owner published, from which a later period's grant is made.
async fn prepared_pool_parts(
    durable: bool,
    recurring: bool,
    cap: Option<i64>,
    pool_policy: bool,
) -> (
    Fixture,
    crate::management_pool_types::PoolAgentRequest,
    PendingManagedAssignment,
    MatrixFixture,
    Option<(
        crate::management_types::Admission,
        crate::management_allocation_types::ResourceGrantView,
    )>,
) {
    use crate::management_pool_types::DecidePoolAgent;
    use crate::management_tests::allocations::pool_agents;
    let mut f = pool_agents::isolated_fixture().await;
    f.policy = f
        .policy
        .with_agent_admission(true)
        .with_agent_executor(true)
        .with_agent_matrix_provisioning(true)
        .with_shared_execution(true)
        .with_shared_thread_context(true)
        .with_shared_successors(true)
        .with_shared_durable_intake(durable)
        .with_shared_demands(durable);
    let mut published = None;
    let pool = if recurring {
        f.policy = f.policy.with_pool_grant_succession(true);
        f.domain.set_pool_grant_succession(true);
        let pool = admitted(&f).await;
        let mut grant = grant_input(&f, &pool, &f.outsider.p).await;
        let (calendar, period) = recurring_fixture_calendar(now_ms() as u64);
        grant.receipt.version = if pool_policy {
            6
        } else if cap.is_some() {
            5
        } else {
            4
        };
        if pool_policy {
            grant.receipt.renewal_mode = Some(crate::recurring_quota::RenewalMode::Automatic);
        }
        grant.receipt.per_request_tokens = cap;
        grant.receipt.admission_request_id = Some(pool.request.id.clone());
        grant.receipt.calendar = Some(calendar);
        grant.receipt.period_key = period.key;
        grant.receipt.period_start_ms = period.start_ms as i64;
        grant.receipt.period_end_ms = period.end_ms as i64;
        grant.receipt.delegation_expires_at_ms = period.end_ms as i64;
        let grant = f
            .domain
            .publish_management_grant(&f.owner.p, &f.policy, &pool.contribution.id, grant)
            .await
            .unwrap();
        published = Some(grant);
        pool
    } else {
        pool_agents::pool(&f, &f.outsider.p).await
    };
    let mut input = pool_agents::input(&pool, "pool_runtime");
    if recurring && !pool_policy {
        input.renewal_mode = Some(crate::recurring_quota::RenewalMode::Automatic);
    }
    let request = f
        .domain
        .request_pool_agent(&f.outsider.p, &f.policy, &pool.contribution.id, input)
        .await
        .unwrap();
    f.domain
        .decide_pool_agent(
            &f.owner.p,
            &f.policy,
            &request.id,
            DecidePoolAgent {
                command_id: "pool_runtime_approve".into(),
                expected_revision: 1,
                decision: Decision::Approve,
            },
        )
        .await
        .unwrap();
    let delivery = poll(&f).await;
    assert!(delivery.execution_allowed);
    let assignment = f
        .domain
        .record_managed_agent_executor_result(
            &f.owner.p,
            &f.policy,
            id(&delivery),
            reservation(&delivery),
        )
        .await
        .unwrap()
        .assignment
        .unwrap();
    let check = f
        .domain
        .poll_managed_agent_matrix(&f.owner.p, &f.policy, Default::default())
        .await
        .unwrap()
        .unwrap();
    assert!(check.execution_allowed);
    assert!(check.command.space_id.is_empty());
    assert_eq!(check.command.reserve_command.room_id, request.room_id);
    let observation = ManagedAgentMatrixObservation {
        version: 1,
        command_id: check.command.command_id.clone(),
        command_digest: check.command_digest.clone(),
        assignment_id: assignment.id.clone(),
        agent_reservation_id: assignment.agent_reservation_id.clone(),
        reserve_command_digest: check.command.reserve_command_digest.clone(),
        reserve_receipt_digest: assignment.reserve_receipt_digest.clone(),
        observed_ledger_revision: 100,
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
    let events = vec![
        json!({"type":"m.room.create","state_key":"","content":{}}),
        json!({"type":"m.room.join_rules","state_key":"","content":{"join_rule":"invite"}}),
        json!({"type":"m.room.history_visibility","state_key":"","content":{"history_visibility":"joined"}}),
        json!({"type":"m.room.guest_access","state_key":"","content":{"guest_access":"forbidden"}}),
        json!({"type":"m.room.member","state_key":f.outsider.p.mxid,"content":{"membership":"join"}}),
        json!({"type":"m.room.member","state_key":SERVICE,"content":{"membership":"invite"}}),
    ];
    let matrix =
        matrix_fixture_from_states(HashMap::from([(request.room_id.clone(), events)])).await;
    f.domain
        .reconcile_managed_agent_matrix(
            &assignment.id,
            &matrix.gateway,
            &matrix.matrix,
            Some(&f.policy),
        )
        .await
        .unwrap();
    let membership = f
        .domain
        .managed_agent_matrix(&f.outsider.p, &f.policy, &request.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(membership.state, "matrix_verified");
    let calls = matrix.calls.lock().unwrap().clone();
    // A newly created pool room invites the service; it has not joined yet.
    // The service must join before it can invite and join the Agent puppet.
    assert_eq!(calls.iter().filter(|p| p.contains("/join/")).count(), 2);
    assert!(calls.as_slice().first().unwrap().contains("/join/"));
    let parts = published.map(|grant| (pool, grant));
    (f, request, assignment, matrix, parts)
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_claude_opt_in_replays_original_root_and_prevents_unsafe_downgrade() {
    // Retained v4 authority intentionally prevents downgrades. Keep this case
    // isolated from the migration tests that exercise the shared v1 database.
    let (f, request, _assignment, _matrix) = Box::pin(prepared_pool(false)).await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("UPDATE hagency_agent_v1.management_contributions SET runtime='claude' WHERE id=(SELECT pool_contribution_id FROM hagency_agent_v1.management_agent_requests WHERE id=$1)")
        .bind::<Text, _>(&request.id).execute(&mut db).await.unwrap();
    assert!(
        f.domain
            .poll_shared_runtime(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .is_none()
    );
    let claude = f
        .domain
        .poll_shared_runtime_v4(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .expect("v4 executor can claim Claude");
    assert_eq!(claude.command.version, 4);
    assert_eq!(claude.command.runtime().unwrap(), "claude");
    assert!(
        f.domain
            .poll_shared_runtime(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .is_none(),
        "legacy executor must not see or duplicate a Claude root"
    );
    let replay = f
        .domain
        .poll_shared_runtime_v4(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(replay.command_digest, claude.command_digest);
    assert_eq!(replay.command.command_id, claude.command.command_id);
    assert!(
        db.batch_execute(include_str!("management_shared_claude_down.sql"))
            .await
            .unwrap_err()
            .to_string()
            .contains("shared_claude_downgrade_has_runtime")
    );
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_octos_v5_gates_original_and_successor_from_older_workers() {
    #[derive(QueryableByName)]
    struct Check {
        #[diesel(sql_type = Bool)]
        matched: bool,
    }
    let (f, request, _assignment, matrix) = Box::pin(prepared_pool(false)).await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();

    // Upgrade an existing schema, and ensure opening the store is repeatable.
    db.batch_execute(include_str!("management_shared_octos_down.sql"))
        .await
        .unwrap();
    for _ in 0..2 {
        DomainStore::open(&f.url, "example.test", "_hagency_test_")
            .await
            .unwrap();
        assert!(
            sql_query("SELECT version=36 AS matched FROM hagency_agent_v1.management_deployment")
                .get_result::<Check>(&mut db)
                .await
                .unwrap()
                .matched
        );
    }
    sql_query("UPDATE hagency_agent_v1.management_contributions SET runtime='octos' WHERE id=(SELECT pool_contribution_id FROM hagency_agent_v1.management_agent_requests WHERE id=$1)")
        .bind::<Text, _>(&request.id).execute(&mut db).await.unwrap();
    assert!(
        f.domain
            .poll_shared_runtime(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        f.domain
            .poll_shared_runtime_v4(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .is_none()
    );
    let first = f
        .domain
        .poll_shared_runtime_v5(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .expect("v5 worker can claim Octos");
    assert_eq!(first.command.version, 5);
    assert_eq!(first.command.runtime().unwrap(), "octos");
    assert_eq!(first.command.policy, SHARED_OCTOS_POLICY);
    assert!(
        f.domain
            .poll_shared_runtime(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        f.domain
            .poll_shared_runtime_v4(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .is_none()
    );
    let root = f
        .domain
        .poll_shared_runtime_v5(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(root.command_digest, first.command_digest);
    assert_eq!(root.command.command_id, first.command.command_id);

    let duplicate = sql_query("INSERT INTO hagency_agent_v1.management_shared_runtimes(id,assignment_id,payload,digest,created_at_ms,expires_at_ms,permanent_fence) SELECT $1,assignment_id,jsonb_set(payload::jsonb,'{commandId}',to_jsonb($1::text))::text,digest,created_at_ms,expires_at_ms,true FROM hagency_agent_v1.management_shared_runtimes WHERE id=$2")
        .bind::<Text,_>("sex_duplicate_octos").bind::<Text,_>(&root.command.command_id)
        .execute(&mut db).await.unwrap_err().to_string();
    assert!(duplicate.contains("original_shared_runtime"), "{duplicate}");
    assert!(
        db.batch_execute(include_str!("management_shared_octos_down.sql"))
            .await
            .unwrap_err()
            .to_string()
            .contains("shared_octos_downgrade_has_runtime")
    );

    save(&f, &root, "qualified", 200)
        .await
        .unwrap()
        .activity
        .unwrap();
    let stopped = attempts::stop(&f, &root, 220).await;
    let successor = f
        .domain
        .start_shared_attempt(
            &f.owner.p,
            &f.policy,
            attempts::start(&root, &stopped),
            &matrix.gateway,
        )
        .await
        .unwrap();
    assert_eq!(
        successor
            .command
            .original_runtime_command
            .runtime()
            .unwrap(),
        "octos"
    );
    assert!(
        f.domain
            .poll_shared_attempt(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        f.domain
            .poll_shared_attempt_v4(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .is_none()
    );
    let replay = f
        .domain
        .poll_shared_attempt_v5(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(replay.command_digest, successor.command_digest);
    assert_eq!(replay.command.original_runtime_command.version, 5);
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_antigravity_v6_gates_original_and_successor_from_v5_workers() {
    for successors in [false, true] {
        Box::pin(antigravity_original_turn(successors)).await;
    }
}

async fn antigravity_original_turn(successors: bool) {
    let (mut f, request, _, matrix) = Box::pin(prepared_pool(false)).await;
    f.policy = f.policy.with_shared_successors(successors);
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("UPDATE hagency_agent_v1.management_contributions SET runtime='antigravity' WHERE id=(SELECT pool_contribution_id FROM hagency_agent_v1.management_agent_requests WHERE id=$1)")
        .bind::<Text, _>(&request.id)
        .execute(&mut db)
        .await
        .unwrap();

    assert!(
        f.domain
            .poll_shared_runtime_v5(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .is_none()
    );
    let root = f
        .domain
        .poll_shared_runtime_v6(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .expect("v6 worker can claim Antigravity");
    assert_eq!(root.command.version, 6);
    assert_eq!(root.command.runtime().unwrap(), "antigravity");
    assert_eq!(root.command.policy, SHARED_ANTIGRAVITY_POLICY);
    let mut mismatched = root.command.clone();
    mismatched.version = 5;
    assert!(mismatched.runtime().is_err());
    mismatched.version = 6;
    mismatched.policy = SHARED_OCTOS_POLICY.into();
    assert!(mismatched.runtime().is_err());
    assert!(
        f.domain
            .poll_shared_runtime_v5(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .is_none(),
        "v5 workers must not see an issued Antigravity command"
    );

    let first = save(&f, &root, "qualified", 200)
        .await
        .unwrap()
        .activity
        .unwrap();
    let activity = f
        .domain
        .renew_shared_activity(
            &f.owner.p,
            &f.policy,
            SharedActivityRenewInput {
                authority: first.authority,
                renewal_id: "renew_antigravity".into(),
            },
            &matrix.gateway,
        )
        .await
        .unwrap();
    assert_eq!(activity.authority.epoch, 2);
    assert!(matches!(
        f.domain
            .poll_shared_budget_work(
                &f.owner.p,
                &f.policy,
                activity.authority.clone(),
                &matrix.gateway
            )
            .await,
        Err(crate::Error::Conflict("shared_execution_version_required"))
    ));
    complete_private_pool_turn(&f, &root, &activity, &matrix, 201).await;
    f.policy = f.policy.with_shared_successors(true);
    let stopped = attempts::stop(&f, &root, 220).await;
    let successor = f
        .domain
        .start_shared_attempt(
            &f.owner.p,
            &f.policy,
            attempts::start(&root, &stopped),
            &matrix.gateway,
        )
        .await
        .unwrap();
    assert!(
        f.domain
            .poll_shared_attempt_v5(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .is_none()
    );
    let replay = f
        .domain
        .poll_shared_attempt_v6(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .expect("v6 worker can poll the Antigravity successor");
    assert_eq!(replay.command_digest, successor.command_digest);
    assert_eq!(replay.command.original_runtime_command.version, 6);
    assert_eq!(replay.command.original_runtime_digest, root.command_digest);
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_encryption_discovery_session_and_poll_follow_the_same_host_gates() {
    use crate::transport::{Limits, RoutedEvent, TransportStore};

    let (f, room, assignment, matrix) = Box::pin(prepared_pool(true)).await;
    intake_tests::arm(&f, &assignment, &matrix).await;
    let event = RoutedEvent {
        event_id: "$encrypted_pool_delivery:test".into(),
        room_id: room.room_id.clone(),
        sender_mxid: f.outsider.p.mxid.clone(),
        body: String::new(),
        mentioned_mxids: Default::default(),
        thread_root: None,
        encrypted: true,
        is_edit: false,
    };
    f.domain
        .retain_shared_encrypted(&event, now_ms())
        .await
        .unwrap();
    let policy = f.policy.clone().with_shared_budget_execution(true);
    let base = management_app(&f, matrix.gateway.clone()).with_management(policy.clone());
    let transport = TransportStore::open(&f.url, Limits::default())
        .await
        .unwrap();
    let ready = base
        .clone()
        .with_matrix_client(matrix.matrix.clone())
        .with_transport(transport.clone());
    let mut cases = vec![
        (base.clone().with_transport(transport), false),
        (base.with_matrix_client(matrix.matrix.clone()), false),
    ];
    for disabled in [
        policy.clone().with_project_reservations(false),
        policy.clone().with_agent_admission(false),
        policy.clone().with_agent_executor(false),
        policy.clone().with_agent_matrix_provisioning(false),
        policy.clone().with_shared_execution(false),
        policy.clone().with_shared_successors(false),
        policy.clone().with_shared_durable_intake(false),
        policy.clone().with_shared_demands(false),
        policy.with_shared_budget_execution(false),
    ] {
        cases.push((ready.clone().with_management(disabled), false));
    }
    // A held reference is still available when delivery is enabled.
    cases.push((ready, true));
    for (app, enabled) in cases {
        let service = Service::new(app.router());
        let mut public = TestClient::get("https://example.test/hagency/api/v1/discovery")
            .add_header("host", "example.test", true)
            .send(&service)
            .await;
        assert_eq!(public.status_code, Some(StatusCode::OK));
        let discovery: Value = public.take_json().await.unwrap();
        let caps = discovery["capabilities"].as_array().unwrap();
        assert!(caps.iter().any(|c| c == "agent-e2ee-device-v1"));
        assert_eq!(caps.iter().any(|c| c == SHARED_AGENT_E2EE), enabled);
        let mut private = TestClient::get("https://example.test/hagency/api/v1/management/session")
            .add_header("host", "example.test", true)
            .bearer_auth(&f.owner.token)
            .send(&service)
            .await;
        assert_eq!(private.status_code, Some(StatusCode::OK));
        let session: Value = private.take_json().await.unwrap();
        assert_eq!(session["encryptedDeliveryEnabled"], enabled);
        let status = if enabled {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };
        let reply = post(
            &service,
            "shared-execution/crypto/poll",
            &f.owner.token,
            json!({}),
            status,
        )
        .await;
        if enabled {
            let scopes = reply["scopes"].as_array().unwrap();
            assert_eq!(scopes.len(), 1);
            assert_eq!(scopes[0]["assignmentId"], assignment.id);
            assert_eq!(scopes[0]["roomId"], room.room_id);
            assert_eq!(scopes[0]["events"], json!([event]));
        } else {
            assert_eq!(reply["code"], "shared_encryption_unavailable");
            let grant = post(
                &service,
                "shared-execution/crypto/device",
                &f.owner.token,
                json!({"assignmentId":assignment.id}),
                StatusCode::SERVICE_UNAVAILABLE,
            )
            .await;
            assert_eq!(grant["code"], "shared_encryption_unavailable");
        }
    }
}

async fn pending_pool_demand(provider: &str) -> (Fixture, SharedRuntimeDelivery, String) {
    use std::collections::BTreeSet;

    use crate::transport::RoutedEvent;
    #[derive(QueryableByName)]
    struct Puppet {
        #[diesel(sql_type = Text)]
        id: String,
    }
    let (f, request, assignment, matrix) = Box::pin(prepared_pool(true)).await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("UPDATE hagency_agent_v1.management_contributions SET runtime=$2 WHERE id=(SELECT pool_contribution_id FROM hagency_agent_v1.management_agent_requests WHERE id=$1)")
        .bind::<Text,_>(&request.id).bind::<Text,_>(provider).execute(&mut db).await.unwrap();
    intake_tests::arm(&f, &assignment, &matrix).await;
    let root = match provider {
        "octos" => {
            f.domain
                .poll_shared_runtime_v5(&f.owner.p, &f.policy, ExecutorPollInput::default())
                .await
        }
        "antigravity" => {
            f.domain
                .poll_shared_runtime_v6(&f.owner.p, &f.policy, ExecutorPollInput::default())
                .await
        }
        _ => unreachable!(),
    }
    .unwrap()
    .unwrap();
    let puppet = sql_query("SELECT puppet_mxid AS id FROM hagency_agent_v1.management_agent_matrix WHERE assignment_id=$1")
        .bind::<Text,_>(&assignment.id).get_result::<Puppet>(&mut db).await.unwrap().id;
    let event = RoutedEvent {
        event_id: format!("${provider}_demand:test"),
        room_id: request.room_id.clone(),
        sender_mxid: f.outsider.p.mxid.clone(),
        body: "Please inspect the workspace".into(),
        mentioned_mxids: BTreeSet::from([puppet]),
        thread_root: None,
        encrypted: false,
        is_edit: false,
    };
    let received =
        sql_query("SELECT (extract(epoch from clock_timestamp())*1000)::bigint AS count")
            .get_result::<Count>(&mut db)
            .await
            .unwrap()
            .count;
    f.domain
        .route_shared_event(&f.policy, &event, received, &matrix.gateway)
        .await
        .unwrap();
    (f, root, event.event_id)
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_octos_demand_is_visible_only_to_v5_workers() {
    use crate::management_shared_demand_types::SharedDemandPollInput;
    let (f, root, event_id) = Box::pin(pending_pool_demand("octos")).await;
    assert!(
        f.domain
            .poll_shared_demand(&f.owner.p, &f.policy, SharedDemandPollInput::default())
            .await
            .unwrap()
            .demand
            .is_none()
    );
    assert!(
        f.domain
            .poll_shared_demand_v4(&f.owner.p, &f.policy, SharedDemandPollInput::default())
            .await
            .unwrap()
            .demand
            .is_none()
    );
    assert!(
        f.domain
            .poll_shared_demand_v5(&f.owner.p, &f.policy, SharedDemandPollInput::default())
            .await
            .unwrap()
            .demand
            .is_none(),
        "an Octos request must not bind to a first command before it starts"
    );
    save(&f, &root, "qualified", 200).await.unwrap();
    let offered = f
        .domain
        .poll_shared_demand_v5(&f.owner.p, &f.policy, SharedDemandPollInput::default())
        .await
        .unwrap()
        .demand
        .unwrap();
    assert_eq!(offered.offer.event_id, event_id);
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_antigravity_v6_holds_first_event_until_the_original_process_starts() {
    use crate::management_shared_demand_types::SharedDemandPollInput;
    let (f, root, event_id) = Box::pin(pending_pool_demand("antigravity")).await;
    assert!(
        f.domain
            .poll_shared_demand_v6(&f.owner.p, &f.policy, SharedDemandPollInput::default())
            .await
            .unwrap()
            .demand
            .is_none()
    );
    save(&f, &root, "qualified", 200).await.unwrap();
    assert!(
        f.domain
            .poll_shared_demand_v5(&f.owner.p, &f.policy, SharedDemandPollInput::default())
            .await
            .unwrap()
            .demand
            .is_none()
    );
    let offered = f
        .domain
        .poll_shared_demand_v6(&f.owner.p, &f.policy, SharedDemandPollInput::default())
        .await
        .unwrap()
        .demand
        .unwrap();
    assert_eq!(offered.offer.event_id, event_id);
}

/// A carried pool Agent's activity lease follows its pool's capacity chain:
/// with chain lifetimes on it outlasts the month its reserve command names.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn carried_pool_agent_activity_lease_follows_the_capacity_chain() {
    use crate::management_pool_types::DecidePoolAgent;
    use crate::management_tests::allocations::pool_agents::{self, succession};
    let mut f = succession::succession_fixture().await;
    f.policy = f
        .policy
        .with_agent_matrix_provisioning(true)
        .with_shared_execution(true)
        .with_shared_thread_context(true)
        .with_shared_successors(true);
    let pool = admitted(&f).await;
    // The root's month ends in 20 s; its renewal follows without a gap.
    let (root, renewal) = succession::seed_short_chain(&f, &pool, &f.outsider.p, 20_000).await;
    let request = f
        .domain
        .request_pool_agent(
            &f.outsider.p,
            &f.policy,
            &pool.contribution.id,
            pool_agents::input(&pool, "chain_runtime"),
        )
        .await
        .unwrap();
    f.domain
        .decide_pool_agent(
            &f.owner.p,
            &f.policy,
            &request.id,
            DecidePoolAgent {
                command_id: "chain_runtime_approve".into(),
                expected_revision: 1,
                decision: Decision::Approve,
            },
        )
        .await
        .unwrap();
    let delivery = poll(&f).await;
    let assignment = f
        .domain
        .record_managed_agent_executor_result(
            &f.owner.p,
            &f.policy,
            id(&delivery),
            reservation(&delivery),
        )
        .await
        .unwrap()
        .assignment
        .unwrap();
    let check = f
        .domain
        .poll_managed_agent_matrix(&f.owner.p, &f.policy, Default::default())
        .await
        .unwrap()
        .unwrap();
    // Matrix checks are capped by the chain lifetime, not the reserve expiry.
    assert!(check.command.expires_at_ms <= renewal.period_end_ms);
    let observation = ManagedAgentMatrixObservation {
        version: 1,
        command_id: check.command.command_id.clone(),
        command_digest: check.command_digest.clone(),
        assignment_id: assignment.id.clone(),
        agent_reservation_id: assignment.agent_reservation_id.clone(),
        reserve_command_digest: check.command.reserve_command_digest.clone(),
        reserve_receipt_digest: assignment.reserve_receipt_digest.clone(),
        observed_ledger_revision: 100,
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
    let events = vec![
        json!({"type":"m.room.create","state_key":"","content":{}}),
        json!({"type":"m.room.join_rules","state_key":"","content":{"join_rule":"invite"}}),
        json!({"type":"m.room.history_visibility","state_key":"","content":{"history_visibility":"joined"}}),
        json!({"type":"m.room.guest_access","state_key":"","content":{"guest_access":"forbidden"}}),
        json!({"type":"m.room.member","state_key":f.outsider.p.mxid,"content":{"membership":"join"}}),
        json!({"type":"m.room.member","state_key":SERVICE,"content":{"membership":"invite"}}),
    ];
    let matrix =
        matrix_fixture_from_states(HashMap::from([(request.room_id.clone(), events)])).await;
    f.domain
        .reconcile_managed_agent_matrix(
            &assignment.id,
            &matrix.gateway,
            &matrix.matrix,
            Some(&f.policy),
        )
        .await
        .unwrap();
    let runtime = shared_poll(&f).await;
    assert!(runtime.execution_allowed);
    assert_eq!(
        runtime.command.reserve_command.expires_at_ms,
        root.period_end_ms
    );
    let activity = save(&f, &runtime, "qualified", 101)
        .await
        .unwrap()
        .activity
        .unwrap();
    // The lease is the usual 30 s session window, past the root's month end:
    // the renewal already covers that instant.
    assert!(
        activity.expires_at_ms > root.period_end_ms,
        "{} <= {}",
        activity.expires_at_ms,
        root.period_end_ms
    );
    assert!(activity.expires_at_ms <= renewal.period_end_ms);
}

async fn complete_private_pool_turn(
    f: &Fixture,
    runtime: &SharedRuntimeDelivery,
    activity: &SharedActivityLease,
    matrix: &MatrixFixture,
    revision: i64,
) {
    let event = crate::transport::RoutedEvent {
        event_id: "$pool_text".into(),
        room_id: runtime.command.reserve_command.room_id.clone(),
        sender_mxid: f.outsider.p.mxid.clone(),
        body: "Hello pool Agent".into(),
        mentioned_mxids: Default::default(),
        thread_root: None,
        encrypted: false,
        is_edit: false,
    };
    f.domain
        .route_shared_event(&f.policy, &event, now_ms(), &matrix.gateway)
        .await
        .unwrap();
    let work = f
        .domain
        .poll_shared_work(
            &f.owner.p,
            &f.policy,
            activity.authority.clone(),
            &matrix.gateway,
        )
        .await
        .unwrap()
        .unwrap();
    let input = SharedWorkInput {
        authority: activity.authority.clone(),
        work_id: work.id.clone(),
        work_digest: allocation_digest(&work).unwrap(),
    };
    f.domain
        .acknowledge_shared_work(&f.owner.p, &f.policy, input.clone(), &matrix.gateway)
        .await
        .unwrap();
    assert!(
        f.domain
            .start_current_work(&f.owner.p, &f.policy, input, &matrix.gateway)
            .await
            .unwrap()
            .newly_started
    );
    let ticket = work::ticket(f, runtime, &work).await;
    let saved = f
        .domain
        .record_shared_work_result(
            &f.owner.p,
            &f.policy,
            &work.id,
            work::outcome(runtime, &work, &ticket, revision, "completed"),
        )
        .await
        .unwrap();
    assert_eq!(saved.state, "completed");
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn pool_agent_reaches_private_room_and_runtime_without_any_project() {
    let (f, request, _assignment, matrix) = Box::pin(prepared_pool(false)).await;
    let runtime = shared_poll(&f).await;
    assert!(runtime.execution_allowed);
    assert_eq!(runtime.command.reserve_command.room_id, request.room_id);
    assert!(runtime.command.reserve_command.pool_grant.is_some());
    assert!(runtime.command.reserve_command.project_id.is_empty());
    let activity = save(&f, &runtime, "qualified", 101)
        .await
        .unwrap()
        .activity
        .unwrap();
    complete_private_pool_turn(&f, &runtime, &activity, &matrix, 102).await;
    assert!(
        f.domain
            .shared_execution_status(&f.outsider.p, &f.policy, &request.id)
            .await
            .unwrap()
            .unwrap()
            .work_available
    );
    // Discover a completed pool call from the global Work page, then read it
    // through the same bounded history endpoint used for project Agents.
    use crate::management_shared_work_types::{SharedWorkIndexQuery, SharedWorkQuery};
    assert!(
        f.domain
            .shared_work_index(&f.outsider.p, &f.policy, SharedWorkIndexQuery::default())
            .await
            .unwrap()
            .items
            .is_empty()
    );
    for reader in [&f.outsider.p, &f.owner.p, &f.coordinator.p] {
        let page = f
            .domain
            .shared_work_index(
                reader,
                &f.policy,
                SharedWorkIndexQuery {
                    include_pool_agents: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(page.items.len(), 1);
        let entry = &page.items[0];
        assert_eq!(entry.request_id, request.id);
        assert_eq!(entry.project_id, None);
        assert_eq!(entry.project_name, None);
        assert_eq!(entry.pool_id.as_deref(), Some(request.pool_id.as_str()));
        assert!(
            entry
                .pool_name
                .as_ref()
                .is_some_and(|name| !name.is_empty())
        );
        let history = f
            .domain
            .shared_work_history(
                reader,
                &f.policy,
                &entry.request_id,
                SharedWorkQuery::default(),
            )
            .await
            .unwrap();
        assert_eq!(history.items.len(), 1);
        assert_eq!(history.items[0].state, "completed");
        assert_eq!(
            history.items[0]
                .usage
                .as_ref()
                .unwrap()
                .known_consumed_tokens,
            17
        );
        assert!(
            f.domain
                .shared_work_index(
                    reader,
                    &f.policy,
                    SharedWorkIndexQuery {
                        include_pool_agents: true,
                        after: Some(request.id.clone()),
                        ..Default::default()
                    }
                )
                .await
                .unwrap()
                .items
                .is_empty()
        );
        assert!(
            f.domain
                .shared_work_index(
                    reader,
                    &f.policy,
                    SharedWorkIndexQuery {
                        include_pool_agents: true,
                        project_id: Some("unrelated_project".into()),
                        ..Default::default()
                    }
                )
                .await
                .unwrap()
                .items
                .is_empty()
        );
    }
    let unrelated = actor(&f.auth, "unrelated_pool_history_reader").await;
    for reader in [&f.admin.p, &unrelated.p] {
        assert!(
            f.domain
                .shared_work_index(
                    reader,
                    &f.policy,
                    SharedWorkIndexQuery {
                        include_pool_agents: true,
                        ..Default::default()
                    }
                )
                .await
                .unwrap()
                .items
                .is_empty()
        );
        assert!(
            f.domain
                .shared_work_history(reader, &f.policy, &request.id, SharedWorkQuery::default())
                .await
                .is_err()
        );
    }

    let stopped = attempts::stop(&f, &runtime, 103).await;
    let next = f
        .domain
        .start_shared_attempt(
            &f.owner.p,
            &f.policy,
            attempts::start(&runtime, &stopped),
            &matrix.gateway,
        )
        .await
        .unwrap();
    assert_eq!(next.command.process_attempt, 2);
    f.domain
        .stop_pool_agent(
            &f.owner.p,
            &request.id,
            RevokeInput {
                command_id: "stop_pool_runtime".into(),
                expected_revision: 2,
            },
        )
        .await
        .unwrap();
    assert!(
        !f.domain
            .shared_execution_status(&f.outsider.p, &f.policy, &request.id)
            .await
            .unwrap()
            .unwrap()
            .work_available
    );
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn pool_agent_topup_is_approved_only_by_resource_owner_and_preserves_original_reservation() {
    use crate::management_agent_budget_types::*;
    let (mut f, request, ..) = Box::pin(prepared_pool(true)).await;
    f.policy = f.policy.with_agent_budget_deltas(true);
    let b = f
        .domain
        .agent_budget(&f.outsider.p, &f.policy, &request.id)
        .await
        .unwrap();
    assert!(b.can_request);
    assert!(
        f.domain
            .agent_budget(&f.admin.p, &f.policy, &request.id)
            .await
            .is_err()
    );
    let top = f
        .domain
        .request_agent_topup(
            &f.outsider.p,
            &f.policy,
            &request.id,
            RequestAgentTopUp {
                approve_immediately: false,
                owner_funded: false,
                command_id: "pool_topup_request".into(),
                expected_request_revision: b.request_revision,
                expected_assignment_generation: b.assignment_generation,
                expected_budget_revision: b.budget_revision,
                expected_budget_digest: b.budget_digest,
                add_tokens: 100,
                purpose: "Continue the same pool Agent".into(),
            },
        )
        .await
        .unwrap()
        .top_up;
    assert!(!top.can_decide);
    let owner_view = f
        .domain
        .agent_topup(&f.owner.p, &f.policy, &top.id)
        .await
        .unwrap();
    assert!(owner_view.can_decide);
    let decide = DecideAgentTopUp {
        command_id: "pool_topup_decision".into(),
        expected_revision: top.revision,
        expected_authority_revision: top.authority_revision,
        decision: Decision::Approve,
    };
    assert!(
        f.domain
            .decide_agent_topup(&f.outsider.p, &f.policy, &top.id, decide.clone())
            .await
            .is_err()
    );
    assert!(
        f.domain
            .decide_agent_topup(&f.admin.p, &f.policy, &top.id, decide.clone())
            .await
            .is_err()
    );
    f.domain
        .decide_agent_topup(&f.owner.p, &f.policy, &top.id, decide)
        .await
        .unwrap();
    let d = f
        .domain
        .poll_agent_budget(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .unwrap();
    assert!(d.application_allowed);
    let c = &d.command;
    assert!(c.reserve_command.pool_grant.is_some());
    assert_eq!(c.approving_administrator_mxid, f.owner.p.mxid);
    assert_eq!(c.reserve_command.requested_tokens, 100);
    let mut forged = c.clone();
    forged.approving_administrator_mxid = f.outsider.p.mxid.clone();
    assert!(forged.validate("test.local").is_err());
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
        budget_revision: 2,
        budget_digest: next_budget_digest(c, 200).unwrap(),
        previous_ceiling_tokens: 100,
        applied_delta_tokens: 100,
        effective_ceiling_tokens: 200,
        ledger_revision: 200,
        period_key: c.reserve_command.period_key.clone(),
        reason: None,
    };
    f.domain
        .record_agent_budget(
            &f.owner.p,
            &c.command_id,
            AgentBudgetResult {
                command_digest: d.command_digest,
                token: d.token,
                receipt,
            },
        )
        .await
        .unwrap();
    let b = f
        .domain
        .agent_budget(&f.outsider.p, &f.policy, &request.id)
        .await
        .unwrap();
    assert_eq!(
        (
            b.original_ceiling_tokens,
            b.effective_ceiling_tokens,
            b.budget_revision
        ),
        (100, 200, 2)
    );
    assert_eq!(
        f.domain
            .pool_agent_request(&f.outsider.p, &request.id)
            .await
            .unwrap()
            .requested_tokens,
        100
    );
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn pool_owner_can_fund_beyond_published_grant_but_manager_cannot() {
    use crate::management_agent_budget_types::*;
    let (mut f, request, ..) = Box::pin(prepared_pool(true)).await;
    f.policy = f.policy.with_agent_budget_deltas(true);
    let b = f
        .domain
        .agent_budget(&f.owner.p, &f.policy, &request.id)
        .await
        .unwrap();
    assert!(!b.can_request && b.can_owner_fund);
    assert!(
        f.domain
            .agent_budget(&f.admin.p, &f.policy, &request.id)
            .await
            .is_err()
    );
    let input = RequestAgentTopUp {
        approve_immediately: false,
        owner_funded: true,
        command_id: "pool_topup_request".into(),
        expected_request_revision: b.request_revision,
        expected_assignment_generation: b.assignment_generation,
        expected_budget_revision: b.budget_revision,
        expected_budget_digest: b.budget_digest,
        add_tokens: 2000000,
        purpose: "Continue the same pool Agent".into(),
    };
    assert!(
        f.domain
            .request_agent_topup(&f.outsider.p, &f.policy, &request.id, input.clone())
            .await
            .is_err()
    );
    assert!(
        f.domain
            .request_agent_topup(&f.admin.p, &f.policy, &request.id, input.clone())
            .await
            .is_err()
    );
    let mut delegated = input.clone();
    delegated.owner_funded = false;
    assert!(
        f.domain
            .request_agent_topup(&f.outsider.p, &f.policy, &request.id, delegated)
            .await
            .is_err()
    );
    let top = f
        .domain
        .request_agent_topup(&f.owner.p, &f.policy, &request.id, input.clone())
        .await
        .unwrap()
        .top_up;
    assert_eq!(
        f.domain
            .request_agent_topup(&f.owner.p, &f.policy, &request.id, input)
            .await
            .unwrap()
            .top_up
            .id,
        top.id
    );
    assert!(top.can_decide && top.can_cancel && top.owner_funded);
    let owner_view = f
        .domain
        .agent_topup(&f.owner.p, &f.policy, &top.id)
        .await
        .unwrap();
    assert!(owner_view.can_decide);
    let decide = DecideAgentTopUp {
        command_id: "pool_topup_decision".into(),
        expected_revision: top.revision,
        expected_authority_revision: top.authority_revision,
        decision: Decision::Approve,
    };
    assert!(
        f.domain
            .decide_agent_topup(&f.outsider.p, &f.policy, &top.id, decide.clone())
            .await
            .is_err()
    );
    assert!(
        f.domain
            .decide_agent_topup(&f.admin.p, &f.policy, &top.id, decide.clone())
            .await
            .is_err()
    );
    f.domain
        .decide_agent_topup(&f.owner.p, &f.policy, &top.id, decide)
        .await
        .unwrap();
    let d = f
        .domain
        .poll_agent_budget(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .unwrap();
    assert!(d.application_allowed);
    let c = &d.command;
    assert!(c.owner_funded && c.version == 2);
    assert!(
        c.add_tokens
            > c.reserve_command
                .pool_grant
                .as_ref()
                .unwrap()
                .allocated_tokens
    );
    assert_eq!(c.approving_administrator_mxid, f.owner.p.mxid);
    assert_eq!(c.reserve_command.requested_tokens, 100);
    let mut forged = c.clone();
    forged.approving_administrator_mxid = f.outsider.p.mxid.clone();
    assert!(forged.validate("test.local").is_err());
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
        budget_revision: 2,
        budget_digest: next_budget_digest(c, 200).unwrap(),
        previous_ceiling_tokens: 100,
        applied_delta_tokens: 2000000,
        effective_ceiling_tokens: 2000100,
        ledger_revision: 200,
        period_key: c.reserve_command.period_key.clone(),
        reason: None,
    };
    f.domain
        .record_agent_budget(
            &f.owner.p,
            &c.command_id,
            AgentBudgetResult {
                command_digest: d.command_digest,
                token: d.token,
                receipt,
            },
        )
        .await
        .unwrap();
    let b = f
        .domain
        .agent_budget(&f.outsider.p, &f.policy, &request.id)
        .await
        .unwrap();
    assert_eq!(
        (
            b.original_ceiling_tokens,
            b.effective_ceiling_tokens,
            b.budget_revision
        ),
        (100, 2000100, 2)
    );
    assert_eq!(
        f.domain
            .pool_agent_request(&f.outsider.p, &request.id)
            .await
            .unwrap()
            .requested_tokens,
        100
    );
}

/// What `reader` reads of `event` in `room`: its state, its reason, the
/// record that ended it, and whether they may send it again.
async fn status_of(f: &Fixture, room: &str, reader: &Principal, event: &str) -> Value {
    let query = serde_json::from_value(json!({"roomId": room})).unwrap();
    let read = f.domain.shared_approvals(reader, query).await.unwrap();
    let row = read["executions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["eventId"] == event)
        .cloned()
        .unwrap_or_else(|| panic!("{event} is among the reader's newest messages"));
    json!([
        row["state"],
        row["reason"],
        row["endReason"],
        row["canSendAgain"]
    ])
}
/// Where the period of `assignment`'s Agent that holds `now` ends.
async fn period_end(db: &mut AsyncPgConnection, assignment: &str, now: i64) -> i64 {
    #[derive(QueryableByName)]
    struct Saved {
        #[diesel(sql_type=Text)]
        payload: String,
    }
    let saved = sql_query("SELECT t.calendar AS payload FROM hagency_agent_v1.management_agent_recurring_terms t JOIN hagency_agent_v1.management_shared_assignments a ON a.request_id=t.request_id WHERE a.id=$1")
        .bind::<Text, _>(assignment)
        .get_result::<Saved>(db)
        .await
        .unwrap();
    let calendar: crate::recurring_quota::Calendar = serde_json::from_str(&saved.payload).unwrap();
    calendar.period_at(now as u64).unwrap().end_ms as i64
}
/// Publishes the renewal of `request`'s pool grant for the period that
/// begins at `turn`, as its owner's computer does before the turn.
async fn renew_pool_grant(
    f: &Fixture,
    request: &crate::management_pool_types::PoolAgentRequest,
    turn: i64,
) {
    #[derive(QueryableByName)]
    struct Pool {
        #[diesel(sql_type=Text)]
        grant_id: String,
        #[diesel(sql_type=BigInt)]
        revision: i64,
    }
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    let pool = sql_query("SELECT r.pool_grant_id AS grant_id,c.revision FROM hagency_agent_v1.management_agent_requests r JOIN hagency_agent_v1.management_contributions c ON c.id=r.pool_contribution_id WHERE r.id=$1")
        .bind::<Text, _>(&request.id)
        .get_result::<Pool>(&mut db)
        .await
        .unwrap();
    let grant = f
        .domain
        .management_resource_grant(&f.owner.p, &f.policy, &pool.grant_id)
        .await
        .unwrap();
    let mut receipt = grant.receipt.clone();
    let next = receipt
        .calendar
        .as_ref()
        .unwrap()
        .period_at(turn as u64)
        .unwrap();
    receipt.grant_id = format!("mgs_{}", &crate::secret_token()[..32]);
    receipt.grant_revision += 1;
    receipt.ledger_revision += 1;
    receipt.period_key = next.key;
    receipt.period_start_ms = next.start_ms as i64;
    receipt.period_end_ms = next.end_ms as i64;
    receipt.delegation_expires_at_ms = next.end_ms as i64;
    receipt.succession = Some(crate::management_allocation_types::GrantSuccession {
        kind: "renewal".into(),
        predecessor_grant_id: grant.id.clone(),
        predecessor_receipt_digest: grant.receipt_digest.clone(),
        carried_children: 0,
        carried_retained_tokens: 0,
    });
    f.domain
        .publish_management_grant_successor(
            &f.owner.p,
            &f.policy,
            &grant.id,
            crate::management_allocation_types::SucceedGrantInput {
                command_id: "renew_for_the_next_period".into(),
                expected_contribution_revision: pool.revision,
                expected_predecessor_revision: grant.revision,
                receipt,
            },
        )
        .await
        .unwrap();
}

async fn chat_status_case(begun: bool) {
    #[derive(QueryableByName)]
    struct Puppet {
        #[diesel(sql_type=Text)]
        payload: String,
    }
    let (f, request, assignment, matrix) = Box::pin(prepared_pool_calendar(true, true)).await;
    let runtime = shared_poll(&f).await;
    let activity = save(&f, &runtime, "qualified", 101)
        .await
        .unwrap()
        .activity
        .unwrap();
    let event = crate::transport::RoutedEvent {
        event_id: "$status_work".into(),
        room_id: request.room_id.clone(),
        sender_mxid: f.outsider.p.mxid.clone(),
        body: "Research this".into(),
        mentioned_mxids: Default::default(),
        thread_root: None,
        encrypted: false,
        is_edit: false,
    };
    f.domain
        .route_shared_event(&f.policy, &event, now_ms(), &matrix.gateway)
        .await
        .unwrap();
    let work = f
        .domain
        .poll_shared_work(
            &f.owner.p,
            &f.policy,
            activity.authority.clone(),
            &matrix.gateway,
        )
        .await
        .unwrap()
        .unwrap();
    let input = SharedWorkInput {
        authority: activity.authority.clone(),
        work_id: work.id.clone(),
        work_digest: allocation_digest(&work).unwrap(),
    };
    f.domain
        .acknowledge_shared_work(&f.owner.p, &f.policy, input.clone(), &matrix.gateway)
        .await
        .unwrap();
    if begun {
        f.domain
            .start_current_work(&f.owner.p, &f.policy, input.clone(), &matrix.gateway)
            .await
            .unwrap();
    }
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    let puppet = sql_query(
        "SELECT puppet_mxid AS payload FROM hagency_agent_v1.management_agent_matrix WHERE assignment_id=$1",
    )
    .bind::<Text, _>(&assignment.id)
    .get_result::<Puppet>(&mut db)
    .await
    .unwrap()
    .payload;
    let rows = async |p: &Principal| {
        let query = serde_json::from_value(json!({"roomId":request.room_id})).unwrap();
        f.domain.shared_approvals(p, query).await.unwrap()["executions"].clone()
    };
    let read = async |p: &Principal| rows(p).await[0].clone();
    // Each row names its Agent. A message that has not ended is not sent again.
    for who in [&f.outsider.p, &f.owner.p] {
        let row = read(who).await;
        assert_eq!(row["eventId"], "$status_work");
        assert_eq!(row["agentMxid"], json!(puppet));
        assert_eq!(row["reason"], Value::Null);
        assert_eq!(row["canSendAgain"], false);
        // What the answer is worked out from stays on the server.
        assert!(row.get("fromViewer").is_none() && row.get("agentAvailable").is_none());
        // Only an outcome that is unknown offers a review of the records.
        assert!(row.get("viewerCanReview").is_none());
    }
    // The process ends.
    attempts::stop(&f, &runtime, 103).await;
    let ended = read(&f.outsider.p).await;
    if begun {
        // It may have acted: unknown, never "never started", and not sent again.
        assert_eq!(
            (&ended["state"], &ended["reason"], &ended["canSendAgain"]),
            (&json!("unknown"), &Value::Null, &json!(false))
        );
        // Who may review the Agent's original task records, by the rule of
        // the review's own list: its manager, who sent the message here,
        // and the owner of its pool.
        for who in [&f.outsider.p, &f.owner.p] {
            assert_eq!(read(who).await["viewerCanReview"], true);
        }
        // A sender who neither manages nor administers the Agent may not:
        // the same message, as sent by someone else.
        db.batch_execute(
            "ALTER TABLE hagency_agent_v1.management_shared_intake DISABLE TRIGGER USER",
        )
        .await
        .unwrap();
        sql_query("UPDATE hagency_agent_v1.management_shared_intake SET event_payload=jsonb_set(event_payload::jsonb,'{sender_mxid}',to_jsonb($2::text))::text WHERE assignment_id=$1 AND event_id='$status_work'")
            .bind::<Text, _>(&assignment.id)
            .bind::<Text, _>(&f.admin.p.mxid)
            .execute(&mut db)
            .await
            .unwrap();
        db.batch_execute(
            "ALTER TABLE hagency_agent_v1.management_shared_intake ENABLE TRIGGER USER",
        )
        .await
        .unwrap();
        let other = read(&f.admin.p).await;
        assert_eq!(
            (
                &other["eventId"],
                &other["state"],
                &other["viewerCanReview"]
            ),
            (&json!("$status_work"), &json!("unknown"), &json!(false))
        );
        assert_eq!(read(&f.owner.p).await["viewerCanReview"], true);
    } else {
        assert_eq!(
            (&ended["state"], &ended["reason"]),
            (&json!("cancelled"), &json!("never_started"))
        );
        assert!(ended.get("viewerCanReview").is_none());
        // The reason is a fact: a start is refused from now on.
        assert!(
            f.domain
                .start_current_work(&f.owner.p, &f.policy, input, &matrix.gateway)
                .await
                .is_err()
        );
        assert_eq!(read(&f.outsider.p).await["reason"], "never_started");
        // Its sender can send it again; the resource's owner, who did not
        // send it, cannot.
        assert_eq!(ended["canSendAgain"], true);
        let owner = read(&f.owner.p).await;
        assert_eq!(
            (&owner["reason"], &owner["canSendAgain"]),
            (&json!("never_started"), &json!(false))
        );
        // One criterion for every message that ended without a turn: also
        // one that was still waiting when the Agent was stopped, and one that
        // arrived while it was stopped. None is offered while the Agent is
        // stopped (a new message would end the same way), each is once it
        // runs again.
        let mut later = event.clone();
        later.event_id = "$status_waiting".into();
        f.domain
            .route_shared_event(&f.policy, &later, now_ms(), &matrix.gateway)
            .await
            .unwrap();
        assert_eq!(
            (
                &read(&f.outsider.p).await["state"],
                &read(&f.outsider.p).await["canSendAgain"]
            ),
            (&json!("pending"), &json!(false)),
            "a message that still waits is not sent again"
        );
        let revision = f
            .domain
            .shared_run_control(&f.outsider.p, &assignment.id)
            .await
            .unwrap()
            .revision;
        for (command, revision, mode, offered) in [
            ("status_pause", revision, "paused", false),
            ("status_resume", revision + 1, "running", true),
        ] {
            f.domain
                .change_shared_run_control(
                    &f.outsider.p,
                    &f.policy,
                    &assignment.id,
                    intake_tests::change(command, revision, mode),
                    &matrix.gateway,
                )
                .await
                .unwrap();
            if mode == "paused" {
                later.event_id = "$status_while_stopped".into();
                f.domain
                    .route_shared_event(&f.policy, &later, now_ms(), &matrix.gateway)
                    .await
                    .unwrap();
            }
            let all = rows(&f.outsider.p).await;
            let seen: Vec<_> = all
                .as_array()
                .unwrap()
                .iter()
                .map(|row| {
                    (
                        row["eventId"].as_str().unwrap(),
                        row["state"].as_str().unwrap(),
                        row["reason"].as_str().unwrap(),
                        row["canSendAgain"].as_bool().unwrap(),
                    )
                })
                .collect();
            assert_eq!(
                seen,
                [
                    (
                        "$status_while_stopped",
                        "paused",
                        "paused_at_receipt",
                        offered
                    ),
                    ("$status_waiting", "cancelled", "explicit_stop", offered),
                    ("$status_work", "cancelled", "never_started", offered),
                ],
                "{mode}"
            );
            // Never to the resource's owner, who sent none of them.
            assert!(
                rows(&f.owner.p)
                    .await
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|row| row["canSendAgain"] == false)
            );
        }
        // Offered only while the Agent can take a new message: not while
        // its membership of the room is unconfirmed (as the Matrix check
        // records it), nor once its reservation is withdrawn. Each message
        // keeps the record that ended it.
        let ends = async || {
            rows(&f.outsider.p)
                .await
                .as_array()
                .unwrap()
                .iter()
                .map(|row| (row["endReason"].clone(), row["canSendAgain"].clone()))
                .collect::<Vec<_>>()
        };
        let all = |offered: bool| {
            ["paused_at_receipt", "explicit_stop", "never_started"]
                .map(|end| (json!(end), json!(offered)))
                .to_vec()
        };
        for (state, offered) in [("waiting_native", false), ("matrix_verified", true)] {
            sql_query("UPDATE hagency_agent_v1.management_agent_matrix SET state=$2 WHERE assignment_id=$1")
                .bind::<Text, _>(&assignment.id)
                .bind::<Text, _>(state)
                .execute(&mut db)
                .await
                .unwrap();
            assert_eq!(ends().await, all(offered), "{state}");
        }
        sql_query("UPDATE hagency_agent_v1.management_agent_intents SET state='fenced' WHERE request_id=$1 AND state<>'fenced'")
            .bind::<Text, _>(&request.id)
            .execute(&mut db)
            .await
            .unwrap();
        assert!(
            ends()
                .await
                .iter()
                .all(|(_, offered)| offered == &json!(false)),
            "a withdrawn Agent is not offered"
        );
    }
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn chat_status_names_agent_and_sender_and_says_accepted_work_never_started() {
    Box::pin(chat_status_case(false)).await;
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn chat_status_keeps_work_that_began_unknown_when_its_process_ends() {
    Box::pin(chat_status_case(true)).await;
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn pool_chat_status_reports_interruption_and_budget_block_without_cross_user_leakage() {
    let (f, request, assignment, matrix) = Box::pin(prepared_pool_calendar(true, true)).await;
    let runtime = shared_poll(&f).await;
    let activity = save(&f, &runtime, "qualified", 101)
        .await
        .unwrap()
        .activity
        .unwrap();
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    let mut event = crate::transport::RoutedEvent {
        event_id: "$research_status".into(),
        room_id: request.room_id.clone(),
        sender_mxid: f.outsider.p.mxid.clone(),
        body: "Research this".into(),
        mentioned_mxids: Default::default(),
        thread_root: Some("$research_thread".into()),
        encrypted: false,
        is_edit: false,
    };
    f.domain
        .route_shared_event(&f.policy, &event, now_ms(), &matrix.gateway)
        .await
        .unwrap();
    let query = json!({"roomId":request.room_id});
    let value = f
        .domain
        .shared_approvals(
            &f.outsider.p,
            serde_json::from_value(query.clone()).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(value["executions"][0]["state"], "pending");
    assert_eq!(value["executions"][0]["threadRoot"], "$research_thread");
    assert!(value["executions"][0].get("body").is_none());
    let work = f
        .domain
        .poll_shared_work(
            &f.owner.p,
            &f.policy,
            activity.authority.clone(),
            &matrix.gateway,
        )
        .await
        .unwrap()
        .unwrap();
    let input = SharedWorkInput {
        authority: activity.authority.clone(),
        work_id: work.id.clone(),
        work_digest: allocation_digest(&work).unwrap(),
    };
    f.domain
        .acknowledge_shared_work(&f.owner.p, &f.policy, input.clone(), &matrix.gateway)
        .await
        .unwrap();
    f.domain
        .start_current_work(&f.owner.p, &f.policy, input, &matrix.gateway)
        .await
        .unwrap();
    let value = f
        .domain
        .shared_approvals(
            &f.outsider.p,
            serde_json::from_value(query.clone()).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(value["executions"][0]["state"], "started");
    let stopped = attempts::stop(&f, &runtime, 103).await;
    let pool = f
        .domain
        .pool_agent_request(&f.outsider.p, &request.id)
        .await
        .unwrap();
    assert_eq!(
        pool.current_period.unwrap().remaining_tokens,
        None,
        "stopping the process cannot settle its unknown work"
    );
    for who in [&f.outsider.p, &f.owner.p] {
        let index = f
            .domain
            .shared_work_index(
                who,
                &f.policy,
                crate::management_shared_work_types::SharedWorkIndexQuery {
                    include_pool_agents: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let item = index
            .items
            .iter()
            .find(|v| v.request_id == request.id)
            .expect("pool work is recoverable without a Project");
        assert!(item.project_id.is_none() && item.project_name.is_none());
    }
    assert!(
        f.domain
            .shared_work_index(
                &f.admin.p,
                &f.policy,
                crate::management_shared_work_types::SharedWorkIndexQuery {
                    include_pool_agents: true,
                    ..Default::default()
                }
            )
            .await
            .unwrap()
            .items
            .is_empty()
    );

    assert_eq!(
        f.domain
            .pool_agent_request(&f.outsider.p, &request.id)
            .await
            .unwrap()
            .runtime_state
            .as_deref(),
        Some("stopped")
    );
    let value = f
        .domain
        .shared_approvals(
            &f.outsider.p,
            serde_json::from_value(query.clone()).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(value["executions"][0]["state"], "unknown");
    event.event_id = "$budget_block_status".into();
    f.domain
        .route_shared_event(&f.policy, &event, now_ms(), &matrix.gateway)
        .await
        .unwrap();
    let offered = f
        .domain
        .poll_shared_demand(
            &f.owner.p,
            &f.policy,
            serde_json::from_value(json!({})).unwrap(),
        )
        .await
        .unwrap()
        .demand
        .unwrap();
    let mut budget = attempts::start(&runtime, &stopped).budget_observation;
    budget.allocated_tokens = request.requested_tokens;
    budget.retained_tokens = budget.allocated_tokens;
    budget.known_consumed_tokens = budget.allocated_tokens;
    budget.remaining_tokens = 0;
    f.domain
        .block_shared_demand(
            &f.owner.p,
            &offered.offer.demand_id,
            crate::management_shared_demand_types::SharedDemandBlockInput {
                demand_digest: offered.demand_digest,
                expected_control_revision: offered.offer.control_revision,
                reason: "budget_blocked".into(),
                budget: Some(budget),
                retries: false,
                reoffers: false,
            },
        )
        .await
        .unwrap();
    // The administrator is not an applicant or a sender. Joining the bound room
    // permits only its generic state; leaving it withdraws even that view.
    let read_room = || async {
        let input =
            serde_json::from_value(json!({"roomId":request.room_id,"roomAllowanceAfter":""}))
                .unwrap();
        let page = f
            .domain
            .shared_approval_room_page(&f.admin.p, input, &matrix.gateway)
            .await
            .unwrap();
        assert_eq!(page["roomAllowanceSupported"], true);
        assert_eq!(page["executions"], json!([]));
        page["roomAllowancePage"].clone()
    };
    member(
        &mut matrix.states.lock().unwrap(),
        &request.room_id,
        &f.admin.p.mxid,
        "leave",
    );
    assert_eq!(read_room().await["items"], json!([]));
    member(
        &mut matrix.states.lock().unwrap(),
        &request.room_id,
        &f.admin.p.mxid,
        "join",
    );
    let visible = read_room().await;
    assert_eq!(visible["items"].as_array().unwrap().len(), 1);
    assert_eq!(visible["items"][0]["state"], "exhausted");
    assert_eq!(visible["items"][0].as_object().unwrap().len(), 2);
    member(
        &mut matrix.states.lock().unwrap(),
        &request.room_id,
        &f.admin.p.mxid,
        "leave",
    );
    assert_eq!(read_room().await["items"], json!([]));
    for principal in [&f.owner.p, &f.outsider.p] {
        let detail = f
            .domain
            .pool_agent_request(principal, &request.id)
            .await
            .unwrap();
        let notice = detail.allowance_notice.unwrap();
        assert_eq!(notice.state, "exhausted");
        let encoded = serde_json::to_value(&notice).unwrap();
        assert_eq!(encoded.as_object().unwrap().len(), 2);
    }
    assert!(
        f.domain
            .pool_agent_request(&f.admin.p, &request.id)
            .await
            .is_err()
    );
    for p in [&f.owner.p, &f.outsider.p] {
        let value = f
            .domain
            .shared_approvals(p, serde_json::from_value(query.clone()).unwrap())
            .await
            .unwrap();
        assert_eq!(value["executions"][0]["eventId"], event.event_id);
        assert_eq!(value["executions"][0]["reason"], "budget_blocked");
        let role = if p.user_id == f.owner.p.user_id {
            "owner"
        } else {
            "manager"
        };
        assert_eq!(
            value["executions"][0]["resourceRecovery"],
            json!({"requestId":request.id,"role":role})
        );
    }
    let hidden = f
        .domain
        .shared_approvals(&f.admin.p, serde_json::from_value(query).unwrap())
        .await
        .unwrap();
    assert_eq!(hidden["executions"], json!([]));
    for room in [json!("!elsewhere:example.test"), Value::Null] {
        let hidden = f
            .domain
            .shared_approvals(
                &f.outsider.p,
                serde_json::from_value(json!({"roomId":room})).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(hidden["executions"], json!([]));
    }
    assert!(sql_query("SELECT count(*)=1 AS matched FROM hagency_agent_v1.management_shared_work WHERE id=$1 AND state='unknown'")
        .bind::<Text,_>(&work.id).get_result::<Check>(&mut db).await.unwrap().matched);
    // A message blocked on usage has ended at once: the calls of this period
    // cannot be accounted for, and a copy would be blocked the same way
    // until the period turns.
    let budget_blocked = event.event_id.clone();
    event.event_id = "$usage_block_status".into();
    f.domain
        .route_shared_event(&f.policy, &event, now_ms(), &matrix.gateway)
        .await
        .unwrap();
    let usage_offer = f
        .domain
        .poll_shared_demand(
            &f.owner.p,
            &f.policy,
            serde_json::from_value(json!({})).unwrap(),
        )
        .await
        .unwrap()
        .demand
        .unwrap();
    assert_eq!(usage_offer.offer.event_id, event.event_id);
    f.domain
        .block_shared_demand(
            &f.owner.p,
            &usage_offer.offer.demand_id,
            crate::management_shared_demand_types::SharedDemandBlockInput {
                demand_digest: usage_offer.demand_digest,
                expected_control_revision: usage_offer.offer.control_revision,
                reason: "usage_unrepresentable".into(),
                budget: None,
                retries: false,
                reoffers: false,
            },
        )
        .await
        .unwrap();
    // It reads as cancelled, its cause as its end (Hagency Desktop
    // 0.5.0-rc.19 reads the reason `usage_unrepresentable` as a wait).
    let usage = |again: bool| json!(["cancelled", null, "usage_unrepresentable", again]);
    assert_eq!(
        status_of(&f, &request.room_id, &f.outsider.p, &event.event_id).await,
        usage(false)
    );
    // Allowance is granted for the period a message arrived in. At the turn
    // of the period the message blocked on allowance ends, not
    // `budget_blocked` any more; no poll records this end, it is read. Its
    // sender may send it, and the one blocked on usage, again once the Agent
    // serves in the new period: once its pool's grant for that period is in
    // place. Before that, its reservation's time is over.
    //
    // The status reads that end one claim window after the turn, so that a
    // poll that read its clock before the turn has committed what it bound.
    let turn = period_end(&mut db, &assignment.id, now_ms()).await;
    let read_at = async |at: i64| {
        f.domain.set_management_test_clock(at).await.unwrap();
        let mut read = Vec::new();
        for reader in [&f.outsider.p, &f.owner.p] {
            for message in [&budget_blocked, &event.event_id] {
                read.push(status_of(&f, &request.room_id, reader, message).await);
            }
        }
        f.domain.reset_management_test_clock().await.unwrap();
        read
    };
    let at_turn = async || read_at(turn + crate::identity::CLAIM_WINDOW_MS).await;
    #[derive(QueryableByName)]
    struct Ends {
        #[diesel(sql_type=BigInt)]
        expires_at_ms: i64,
    }
    let waits_until = sql_query("SELECT expires_at_ms FROM hagency_agent_v1.management_shared_intake WHERE assignment_id=$1 AND event_id=$2")
        .bind::<Text, _>(&assignment.id)
        .bind::<Text, _>(&budget_blocked)
        .get_result::<Ends>(&mut db)
        .await
        .unwrap()
        .expires_at_ms;
    // Unless its own 24 hours ended before the turn (a day of 25 hours), it
    // has not ended yet just before then: it reads as a wait, with no end.
    if waits_until > turn {
        let before = read_at(turn + crate::identity::CLAIM_WINDOW_MS - 1).await;
        for waits in [&before[0], &before[2]] {
            assert_eq!(waits[0], "blocked", "not ended yet: {waits}");
            assert_eq!(waits[2], Value::Null, "not ended yet: {waits}");
            assert_eq!(waits[3], false, "not ended yet: {waits}");
        }
        assert_eq!([&before[1], &before[3]], [&usage(false), &usage(false)]);
    }
    let expired = |again: bool| json!(["expired", "event_expired", "event_expired", again]);
    assert_eq!(
        at_turn().await,
        [expired(false), usage(false), expired(false), usage(false)]
    );
    renew_pool_grant(&f, &request, turn).await;
    assert_eq!(
        at_turn().await,
        [expired(true), usage(true), expired(false), usage(false)]
    );
    f.domain
        .change_shared_run_control(
            &f.outsider.p,
            &f.policy,
            &assignment.id,
            intake_tests::change(
                "pause_after_denial",
                offered.offer.control_revision,
                "paused",
            ),
            &matrix.gateway,
        )
        .await
        .unwrap();
    let refreshed = f
        .domain
        .pool_agent_request(&f.owner.p, &request.id)
        .await
        .unwrap();
    assert!(refreshed.allowance_notice.is_none());
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn pool_agent_is_fenced_by_a_revoked_owner_session_and_not_by_a_shorter_one() {
    #[derive(QueryableByName)]
    struct SavedState {
        #[diesel(sql_type=Text)]
        payload: String,
    }
    async fn intent(db: &mut AsyncPgConnection, request: &str) -> String {
        sql_query("SELECT i.state AS payload FROM hagency_agent_v1.management_agent_intents i WHERE request_id=$1")
            .bind::<Text, _>(request)
            .get_result::<SavedState>(db)
            .await
            .unwrap()
            .payload
    }
    let (f, request, _assignment, _matrix) = Box::pin(prepared_pool(false)).await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    let before = intent(&mut db, &request.id).await;
    assert_ne!(before, "fenced");
    // An end that moves earlier and is still ahead: what a renewal under a
    // lowered window, or with an older access token, used to write.
    sql_query(
        "UPDATE hagency_agent_v1.sessions SET valid_until_ms=valid_until_ms-60000 WHERE id=$1",
    )
    .bind::<Text, _>(&f.owner.p.session_id)
    .execute(&mut db)
    .await
    .unwrap();
    assert_eq!(intent(&mut db, &request.id).await, before);
    // A row written again with nothing revoked.
    sql_query("UPDATE hagency_agent_v1.sessions SET revoked=revoked WHERE id=$1")
        .bind::<Text, _>(&f.owner.p.session_id)
        .execute(&mut db)
        .await
        .unwrap();
    assert_eq!(intent(&mut db, &request.id).await, before);
    sql_query("UPDATE hagency_agent_v1.sessions SET revoked=true WHERE id=$1")
        .bind::<Text, _>(&f.owner.p.session_id)
        .execute(&mut db)
        .await
        .unwrap();
    assert_eq!(intent(&mut db, &request.id).await, "fenced");
    // The fence left a record: when, that a dependency did it, and which one
    // was not as it should be.
    let record = fence_record(&mut db, &request.id).await;
    assert_eq!(record["cause"], "dependency");
    assert_eq!(record["recent"], true);
    assert_eq!(record["facts"]["sessionRevoked"], true);
    assert_eq!(record["facts"]["deviceRevoked"], false);
    assert_eq!(record["facts"]["ownerActive"], true);
    // A reservation is fenced once, and so is its record.
    sql_query(
        "UPDATE hagency_agent_v1.management_agent_intents SET state='fenced' WHERE request_id=$1",
    )
    .bind::<Text, _>(&request.id)
    .execute(&mut db)
    .await
    .unwrap();
    assert_eq!(fence_record(&mut db, &request.id).await, record);
}

/// The same rule through the calls a person makes, not through the table:
/// signing in on another computer, and signing out there, leave this
/// computer's Agents alone, and signing out of this computer's session fences
/// them.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn pool_agent_is_fenced_by_signing_out_its_own_session_only() {
    #[derive(QueryableByName)]
    struct SavedState {
        #[diesel(sql_type=Text)]
        payload: String,
    }
    async fn intent(db: &mut AsyncPgConnection, request: &str) -> String {
        sql_query("SELECT i.state AS payload FROM hagency_agent_v1.management_agent_intents i WHERE request_id=$1")
            .bind::<Text, _>(request)
            .get_result::<SavedState>(db)
            .await
            .unwrap()
            .payload
    }
    let (f, request, _assignment, _matrix) = Box::pin(prepared_pool(false)).await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    let before = intent(&mut db, &request.id).await;
    assert_ne!(before, "fenced");
    // The same person signs in on a second computer: a session and a device
    // of their own.
    let elsewhere = f
        .auth
        .sign_in(
            Identity {
                issuer: "https://example.test/auth/".into(),
                subject: f.owner.p.subject.clone(),
                mxid: f.owner.p.mxid.clone(),
                client_id: "management-test".into(),
                valid_until_ms: now_ms() + 1_000_000,
            },
            now_ms(),
        )
        .await
        .unwrap();
    f.auth
        .register_device(
            &elsewhere.token,
            RegisterDevice {
                installation_id: "second-computer".into(),
                name: "Second computer".into(),
            },
            now_ms(),
        )
        .await
        .unwrap();
    assert_eq!(intent(&mut db, &request.id).await, before);
    // Signing out there revokes that session only.
    f.auth.sign_out(&elsewhere.token).await.unwrap();
    assert_eq!(intent(&mut db, &request.id).await, before);
    // Signing out of the session this computer's device belongs to fences
    // the Agents it executes, and says why.
    f.auth.sign_out(&f.owner.session).await.unwrap();
    assert_eq!(intent(&mut db, &request.id).await, "fenced");
    let record = fence_record(&mut db, &request.id).await;
    assert_eq!(record["cause"], "dependency");
    assert_eq!(record["facts"]["sessionRevoked"], true);
    assert_eq!(record["facts"]["deviceRevoked"], false);
    // Signing out again changes nothing.
    f.auth.sign_out(&f.owner.session).await.unwrap();
    assert_eq!(fence_record(&mut db, &request.id).await, record);
}

/// The records of the fences of the processes of `assignment`, oldest first.
async fn runtime_fence_records(
    db: &mut AsyncPgConnection,
    assignment: &str,
) -> Vec<serde_json::Value> {
    #[derive(QueryableByName)]
    struct Saved {
        #[diesel(sql_type=Text)]
        payload: String,
    }
    sql_query(
        "SELECT json_build_object('cause',f.cause,'facts',f.facts::jsonb)::text AS payload \
         FROM hagency_agent_v1.management_shared_runtime_fences f \
         JOIN hagency_agent_v1.management_shared_runtimes r ON r.id=f.runtime_id \
         WHERE r.assignment_id=$1 ORDER BY f.fenced_at_ms,f.runtime_id",
    )
    .bind::<Text, _>(assignment)
    .load::<Saved>(db)
    .await
    .unwrap()
    .into_iter()
    .map(|saved| serde_json::from_str(&saved.payload).unwrap())
    .collect()
}
/// The record of the fence of `request`'s reservation, or null.
async fn fence_record(db: &mut AsyncPgConnection, request: &str) -> serde_json::Value {
    #[derive(QueryableByName)]
    struct Saved {
        #[diesel(sql_type=Text)]
        payload: String,
    }
    let saved = sql_query(
        "SELECT json_build_object('cause',f.cause,'facts',f.facts::jsonb,'at',f.fenced_at_ms,\
         'recent',f.fenced_at_ms BETWEEN (extract(epoch from clock_timestamp())*1000)::bigint-60000 \
         AND (extract(epoch from clock_timestamp())*1000)::bigint)::text AS payload \
         FROM hagency_agent_v1.management_agent_fences f \
         JOIN hagency_agent_v1.management_agent_intents i ON i.id=f.intent_id WHERE i.request_id=$1",
    )
    .bind::<Text, _>(request)
    .load::<Saved>(db)
    .await
    .unwrap();
    saved
        .into_iter()
        .next()
        .map_or(serde_json::Value::Null, |saved| {
            serde_json::from_str(&saved.payload).unwrap()
        })
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_fence_the_service_makes_is_recorded_as_its_own() {
    let (f, request, _assignment, _matrix) = Box::pin(prepared_pool(false)).await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    // No record before a fence.
    assert!(fence_record(&mut db, &request.id).await.is_null());
    // A name that an earlier statement left in the setting belongs to that
    // statement, not to a later fence.
    db.batch_execute(
        "SELECT set_config('hagency.fence_source','request_cancelled@'||statement_timestamp(),false)",
    )
    .await
    .unwrap();
    // A statement of the service's own that names nothing, as a server from
    // before migration 000158 makes its sweeps and its cancel.
    sql_query("UPDATE hagency_agent_v1.management_agent_intents SET state='fenced' WHERE request_id=$1 AND state<>'fenced'")
        .bind::<Text, _>(&request.id)
        .execute(&mut db)
        .await
        .unwrap();
    let record = fence_record(&mut db, &request.id).await;
    assert_eq!(record["cause"], "service");
    assert_eq!(record["recent"], true);
    assert!(record["facts"]["source"].is_null());
    // Nothing the reservation depends on had changed, and none of its times
    // had ended.
    assert_eq!(record["facts"]["sessionRevoked"], false);
    assert_eq!(record["facts"]["sessionEnded"], false);
    assert_eq!(record["facts"]["deviceRevoked"], false);
    assert_eq!(record["facts"]["deviceGenerationChanged"], false);
    assert_eq!(record["facts"]["startEnded"], false);
    assert!(record["facts"]["requestState"].is_string());
    assert!(record["facts"]["poolState"].is_string());
    assert!(record["facts"]["reserveEndedMsAgo"].as_i64().unwrap() < 0);
    assert!(record["facts"]["poolGrantEndedMsAgo"].as_i64().unwrap() < 0);
    // Going back past the migration stops new records and keeps this one;
    // going forward again puts the rules back over the kept records, and the
    // rule of migration 000158 over the rule of this one.
    let rules = async |db: &mut AsyncPgConnection| {
        sql_query("SELECT count(*) AS count FROM pg_trigger WHERE NOT tgisinternal AND tgname IN('record_agent_fence','record_shared_runtime_fence')")
            .get_result::<Count>(db)
            .await
            .unwrap()
            .count
    };
    db.batch_execute(include_str!(
        "../migrations/domain/2026-11-26-000156_agent_fence_record/down.sql"
    ))
    .await
    .unwrap();
    let back = (
        rules(&mut db).await,
        fence_record(&mut db, &request.id).await,
    );
    db.batch_execute(include_str!(
        "../migrations/domain/2026-11-26-000156_agent_fence_record/up.sql"
    ))
    .await
    .unwrap();
    db.batch_execute(include_str!(
        "../migrations/domain/2026-11-27-000158_agent_fence_source/up.sql"
    ))
    .await
    .unwrap();
    // And the rules of migrations 000160 and 000169 over both, as the tests
    // after this one expect them.
    db.batch_execute(FENCE_WARNINGS_UP).await.unwrap();
    db.batch_execute(REOFFERS_UP).await.unwrap();
    assert_eq!(back, (0, record.clone()));
    assert_eq!(rules(&mut db).await, 2);
    assert_eq!(fence_record(&mut db, &request.id).await, record);
}

const FENCE_WARNINGS_UP: &str =
    include_str!("../migrations/domain/2026-11-28-000160_fence_record_failure_warning/up.sql");
const FENCE_WARNINGS_DOWN: &str =
    include_str!("../migrations/domain/2026-11-28-000160_fence_record_failure_warning/down.sql");
// Migration 000169 re-creates the process's record rule, keeping its
// warning; its up step can run again.
const REOFFERS_UP: &str =
    include_str!("../migrations/domain/2026-12-01-000169_unstarted_work_returns_to_queue/up.sql");
const END_WAITS_UP: &str =
    include_str!("../migrations/domain/2026-11-29-000162_end_waits_of_fenced_reservations/up.sql");
const WORK_CAUSE_UP: &str =
    include_str!("../migrations/domain/2026-11-30-000164_work_given_up_at_its_period/up.sql");
/// Puts the rules of the later migrations back over the earlier ones a test
/// ran again: 000162's record of a reservation's fence, 000169's of a
/// process's, and 000164's rule for the records of work given up, which
/// 000162 re-creates in its own form. Each test that runs an earlier
/// migration again in the shared test database calls it last, as the tests
/// after it expect the current rules, whichever tests run after it (the CI
/// runs every fourth test in a database of its own). A test on a pool
/// fixture has a database of its own and needs none. Each up step can run
/// again.
async fn later_rules(db: &mut AsyncPgConnection) {
    for step in [END_WAITS_UP, REOFFERS_UP, WORK_CAUSE_UP] {
        db.batch_execute(step).await.unwrap();
    }
}

/// Fences `runtime` and the reservation of `request` in one transaction in
/// which every insert of a fence record fails, and rolls it back. Returns
/// whether both fences stood, how many records they left, and the warnings
/// of the database. diesel-async drops those, so this uses a connection of
/// its own.
async fn fence_with_failing_records(
    f: &Fixture,
    runtime: &str,
    request: &str,
) -> (bool, i64, Vec<String>) {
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
    owned
        .batch_execute(
            "BEGIN;\
             ALTER TABLE hagency_agent_v1.management_shared_runtime_fences \
              ADD CONSTRAINT refuse_records CHECK(false) NOT VALID;\
             ALTER TABLE hagency_agent_v1.management_agent_fences \
              ADD CONSTRAINT refuse_records CHECK(false) NOT VALID",
        )
        .await
        .unwrap();
    // Through a reference, so that the client's own `execute` is called and
    // not diesel's, which takes its receiver by value.
    let client = &owned;
    client
        .execute(
            "UPDATE hagency_agent_v1.management_shared_runtimes \
             SET permanent_fence=true,activity_until_ms=0 WHERE id=$1",
            &[&runtime],
        )
        .await
        .unwrap();
    let fenced = client
        .execute(
            "UPDATE hagency_agent_v1.management_agent_intents SET state='fenced' \
             WHERE request_id=$1 AND state<>'fenced'",
            &[&request],
        )
        .await
        .unwrap();
    assert!(fenced > 0, "the reservation was not fenced before");
    let row = client
        .query_one(
            "SELECT (SELECT permanent_fence FROM hagency_agent_v1.management_shared_runtimes WHERE id=$1) \
              AND (SELECT bool_and(state='fenced') FROM hagency_agent_v1.management_agent_intents WHERE request_id=$2) AS stood,\
             (SELECT count(*) FROM hagency_agent_v1.management_shared_runtime_fences WHERE runtime_id=$1)\
             +(SELECT count(*) FROM hagency_agent_v1.management_agent_fences x \
               JOIN hagency_agent_v1.management_agent_intents i ON i.id=x.intent_id WHERE i.request_id=$2) AS records",
            &[&runtime, &request],
        )
        .await
        .unwrap();
    let (stood, records) = (row.get::<_, bool>("stood"), row.get::<_, i64>("records"));
    client.batch_execute("ROLLBACK").await.unwrap();
    drop(owned);
    reader.await.unwrap();
    let warnings = std::iter::from_fn(|| received.try_recv().ok()).collect();
    (stood, records, warnings)
}

/// A fence record that cannot be written still never stands in the way of
/// the fence, and it no longer goes without a trace: the database warns
/// with the ids and the error's SQLSTATE, and nothing else.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_fence_whose_record_fails_goes_ahead_with_a_warning() {
    let (f, r, _admin, _a, _m) = Box::pin(prepared()).await;
    let (d, _activity) = qualify(&f).await;
    let runtime = &d.command.command_id;
    let (stood, records, warnings) = fence_with_failing_records(&f, runtime, &r.id).await;
    assert!(stood);
    assert_eq!(records, 0);
    // 23514 is check_violation, the refusal the test put on the records.
    assert!(
        warnings.contains(&format!(
            "WARNING shared_runtime_fence_record_failed runtime={runtime} assignment={} sqlstate=23514",
            d.command.assignment_id
        )),
        "{warnings:?}"
    );
    let reservation = format!(" request={} sqlstate=23514", r.id);
    assert!(
        warnings.iter().any(
            |w| w.starts_with("WARNING agent_fence_record_failed intent=")
                && w.ends_with(&reservation)
        ),
        "{warnings:?}"
    );
    for w in &warnings {
        assert!(
            w.starts_with("WARNING ") && w.ends_with(" sqlstate=23514"),
            "{warnings:?}"
        );
    }
    // Going back past migration 000160 drops the record again without a
    // word, and the fences still stand; its up step runs again over it.
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute(FENCE_WARNINGS_DOWN).await.unwrap();
    let back = fence_with_failing_records(&f, runtime, &r.id).await;
    for _ in 0..2 {
        db.batch_execute(FENCE_WARNINGS_UP).await.unwrap();
    }
    assert_eq!(back, (true, 0, Vec::new()));
    let again = fence_with_failing_records(&f, runtime, &r.id).await;
    assert_eq!(again, (true, 0, warnings.clone()));
    // Migration 000169's rule over it, as the tests after this one expect
    // it, warns the same way.
    db.batch_execute(REOFFERS_UP).await.unwrap();
    let current = fence_with_failing_records(&f, runtime, &r.id).await;
    assert_eq!(current, (true, 0, warnings));
    later_rules(&mut db).await;
}

/// Moves the end of `request`'s allocation five seconds into the past by the
/// database's clock, as the end of its time does: its state stays `reserved`.
async fn allocation_ended(db: &mut AsyncPgConnection, request: &str) {
    sql_query("UPDATE hagency_agent_v1.management_allocations SET expires_at_ms=(extract(epoch from clock_timestamp())*1000)::bigint-5000 WHERE id=(SELECT allocation_id FROM hagency_agent_v1.management_agent_requests WHERE id=$1)")
        .bind::<Text, _>(request)
        .execute(db)
        .await
        .unwrap();
}

/// A reservation whose time is over reads as healthy by the states of what it
/// stands on, because an allocation keeps its state when its time runs out.
/// Its record names the part of the service that fenced it, and says which
/// of its times had ended.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_fence_for_a_time_that_is_over_names_its_source_and_that_time() {
    let (f, r, _, a) = prepared_matrix().await;
    let m = matrix_fixture(&f, &r).await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    allocation_ended(&mut db, &r.id).await;
    // The Matrix readiness check, with no sweep before it.
    f.domain
        .reconcile_managed_agent_matrix(&a.id, &m.gateway, &m.matrix, Some(&f.policy))
        .await
        .unwrap();
    let record = fence_record(&mut db, &r.id).await;
    assert_eq!(record["cause"], "service");
    assert_eq!(record["facts"]["source"], "matrix_readiness");
    assert_eq!(record["facts"]["requestState"], "approved_waiting_executor");
    assert_eq!(record["facts"]["allocationState"], "reserved");
    assert_eq!(record["facts"]["grantState"], "active");
    let ago = |name: &str| record["facts"][name].as_i64().unwrap();
    assert!((5_000..65_000).contains(&ago("allocationEndedMsAgo")));
    assert!(ago("reserveEndedMsAgo") < 0);
    assert!(ago("grantEndedMsAgo") < 0);
    // A project Agent has no pool grant.
    assert!(record["facts"]["poolGrantEndedMsAgo"].is_null());
    // Going back past migration 000158 keeps the record and puts back the
    // earlier rule, which reads no name; its up step runs again over it.
    let names = async |db: &mut AsyncPgConnection| {
        sql_query("SELECT pg_get_functiondef('hagency_agent_v1.record_agent_fence()'::regprocedure) LIKE '%hagency.fence_source%' AS matched")
            .get_result::<Check>(db)
            .await
            .unwrap()
            .matched
    };
    db.batch_execute(include_str!(
        "../migrations/domain/2026-11-27-000158_agent_fence_source/down.sql"
    ))
    .await
    .unwrap();
    assert!(!names(&mut db).await);
    assert_eq!(fence_record(&mut db, &r.id).await, record);
    for _ in 0..2 {
        db.batch_execute(include_str!(
            "../migrations/domain/2026-11-27-000158_agent_fence_source/up.sql"
        ))
        .await
        .unwrap();
    }
    db.batch_execute(FENCE_WARNINGS_UP).await.unwrap();
    assert!(names(&mut db).await);
    assert_eq!(fence_record(&mut db, &r.id).await, record);
    later_rules(&mut db).await;
}

/// The same end, found by the sweep that runs on each call of the computer
/// that holds the reservation: the record names the sweep.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_fence_by_the_sweep_names_the_sweep() {
    let (f, r, _, _) = prepared_matrix().await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    allocation_ended(&mut db, &r.id).await;
    f.domain
        .poll_managed_agent_executor(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap();
    let record = fence_record(&mut db, &r.id).await;
    assert_eq!(record["cause"], "service");
    assert_eq!(record["facts"]["source"], "project_sweep");
    assert!(record["facts"]["allocationEndedMsAgo"].as_i64().unwrap() >= 5_000);
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn pool_agent_expired_owner_session_waits_without_revoking_reserved_agent() {
    #[derive(QueryableByName)]
    struct SavedState {
        #[diesel(sql_type=Text)]
        payload: String,
    }
    let (f, request, assignment, matrix) = Box::pin(prepared_pool(false)).await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    // A session that ran out fences nothing, however its end came to be in
    // the past: only a revocation does.
    sql_query("UPDATE hagency_agent_v1.sessions SET valid_until_ms=(extract(epoch from clock_timestamp())*1000)::bigint-1 WHERE id=$1")
        .bind::<Text,_>(&f.owner.p.session_id).execute(&mut db).await.unwrap();
    f.domain
        .reconcile_managed_agent_matrix(
            &assignment.id,
            &matrix.gateway,
            &matrix.matrix,
            Some(&f.policy),
        )
        .await
        .unwrap();
    let row: SavedState=sql_query("SELECT i.state AS payload FROM hagency_agent_v1.management_agent_intents i WHERE request_id=$1")
        .bind::<Text,_>(&request.id).get_result(&mut db).await.unwrap();
    assert_ne!(row.payload, "fenced");
    let fences:Count=sql_query("SELECT count(*)::bigint AS count FROM hagency_agent_v1.management_agent_executor_commands w JOIN hagency_agent_v1.management_agent_intents i ON i.id=w.intent_id WHERE i.request_id=$1 AND w.operation='agent.fence'")
        .bind::<Text,_>(&request.id).get_result(&mut db).await.unwrap();
    assert_eq!(fences.count, 0);
    assert!(
        f.domain
            .poll_shared_runtime(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .is_err()
    );
    sql_query("UPDATE hagency_agent_v1.sessions SET valid_until_ms=$2 WHERE id=$1")
        .bind::<Text, _>(&f.owner.p.session_id)
        .bind::<BigInt, _>(crate::api::now_ms() + 1_000_000)
        .execute(&mut db)
        .await
        .unwrap();
    f.domain
        .reconcile_managed_agent_matrix(
            &assignment.id,
            &matrix.gateway,
            &matrix.matrix,
            Some(&f.policy),
        )
        .await
        .unwrap();
    let resumed = shared_poll(&f).await;
    assert_eq!(resumed.command.assignment_id, assignment.id);
    assert!(resumed.execution_allowed);
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn pool_private_chat_without_mentions_retains_promotes_and_resumes_only_applicant_messages() {
    use crate::management_shared_demand_types::SharedDemandStartInput;
    use crate::management_shared_intake_types::SharedIntakeQuery;
    let (f, request, assignment, matrix) = Box::pin(prepared_pool(true)).await;
    let runtime = shared_poll(&f).await;
    let activity = save(&f, &runtime, "qualified", 101)
        .await
        .unwrap()
        .activity
        .unwrap();
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    async fn received(db: &mut AsyncPgConnection) -> i64 {
        sql_query("SELECT (extract(epoch from clock_timestamp())*1000)::bigint AS count")
            .get_result::<Count>(db)
            .await
            .unwrap()
            .count
    }
    let mut event = crate::transport::RoutedEvent {
        event_id: "$plain_pool_chat".into(),
        room_id: request.room_id.clone(),
        sender_mxid: f.outsider.p.mxid.clone(),
        body: "你好".into(),
        mentioned_mxids: Default::default(),
        thread_root: None,
        encrypted: false,
        is_edit: false,
    };
    let puppet = f
        .domain
        .managed_agent_matrix(&f.outsider.p, &f.policy, &request.id)
        .await
        .unwrap()
        .unwrap()
        .puppet_mxid;
    for (i, sender) in [
        f.owner.p.mxid.as_str(),
        f.admin.p.mxid.as_str(),
        puppet.as_str(),
        SERVICE,
    ]
    .iter()
    .enumerate()
    {
        let mut other = event.clone();
        other.event_id = format!("$ignored_pool_sender_{i}");
        other.sender_mxid = sender.to_string();
        f.domain
            .route_shared_event(&f.policy, &other, received(&mut db).await, &matrix.gateway)
            .await
            .unwrap();
    }
    assert!(
        f.domain
            .shared_intake_history(
                &f.outsider.p,
                &assignment.id,
                SharedIntakeQuery { after: None }
            )
            .await
            .unwrap()
            .items
            .is_empty()
    );

    // The applicant may invite others; a joined member is addressed only by mention.
    member(
        &mut matrix.states.lock().unwrap(),
        &request.room_id,
        "@member:example.test",
        "join",
    );
    let mut plain = event.clone();
    plain.event_id = "$pool_member_plain".into();
    plain.sender_mxid = "@member:example.test".into();
    f.domain
        .route_shared_event(&f.policy, &plain, received(&mut db).await, &matrix.gateway)
        .await
        .unwrap();
    assert!(
        f.domain
            .shared_intake_history(
                &f.outsider.p,
                &assignment.id,
                SharedIntakeQuery { after: None }
            )
            .await
            .unwrap()
            .items
            .is_empty()
    );
    member(
        &mut matrix.states.lock().unwrap(),
        &request.room_id,
        "@member:example.test",
        "leave",
    );

    let time = received(&mut db).await;
    for _ in 0..2 {
        f.domain
            .route_shared_event(&f.policy, &event, time, &matrix.gateway)
            .await
            .unwrap();
    }
    let history = f
        .domain
        .shared_intake_history(
            &f.outsider.p,
            &assignment.id,
            SharedIntakeQuery { after: None },
        )
        .await
        .unwrap();
    assert_eq!(
        history
            .items
            .iter()
            .filter(|r| r.event_id == event.event_id)
            .count(),
        1
    );
    assert!(
        history
            .items
            .iter()
            .any(|r| r.event_id == event.event_id && r.state == "pending")
    );
    #[derive(QueryableByName)]
    struct Original {
        #[diesel(sql_type=Text)]
        payload: String,
    }
    let original = sql_query("SELECT event_payload AS payload FROM hagency_agent_v1.management_shared_intake WHERE assignment_id=$1 AND event_id=$2")
        .bind::<Text, _>(&assignment.id).bind::<Text, _>(&event.event_id).get_result::<Original>(&mut db).await.unwrap();
    let original: Value = serde_json::from_str(&original.payload).unwrap();
    assert_eq!(original["mentioned_mxids"], json!([])); // Do not invent a mention in the event journal.

    let work = f
        .domain
        .poll_shared_work(
            &f.owner.p,
            &f.policy,
            activity.authority.clone(),
            &matrix.gateway,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(work.event_id, event.event_id);
    assert_eq!(work.body, "你好");
    assert_eq!(
        f.domain
            .poll_shared_work(
                &f.owner.p,
                &f.policy,
                activity.authority.clone(),
                &matrix.gateway
            )
            .await
            .unwrap()
            .unwrap()
            .id,
        work.id
    );
    let input = SharedWorkInput {
        authority: activity.authority.clone(),
        work_id: work.id.clone(),
        work_digest: allocation_digest(&work).unwrap(),
    };
    f.domain
        .acknowledge_shared_work(&f.owner.p, &f.policy, input.clone(), &matrix.gateway)
        .await
        .unwrap();
    assert!(
        f.domain
            .start_current_work(&f.owner.p, &f.policy, input, &matrix.gateway)
            .await
            .unwrap()
            .newly_started
    );
    let ticket = work::ticket(&f, &runtime, &work).await;
    f.domain
        .record_shared_work_result(
            &f.owner.p,
            &f.policy,
            &work.id,
            work::outcome(&runtime, &work, &ticket, 102, "completed"),
        )
        .await
        .unwrap();
    let stopped = attempts::stop(&f, &runtime, 103).await;

    event.thread_root = Some(event.event_id.clone());
    event.event_id = "$plain_pool_followup".into();
    event.body = "继续".into();
    f.domain
        .route_shared_event(&f.policy, &event, received(&mut db).await, &matrix.gateway)
        .await
        .unwrap();
    let demand = f
        .domain
        .poll_shared_demand(&f.owner.p, &f.policy, Default::default())
        .await
        .unwrap()
        .demand
        .unwrap();
    let next = f
        .domain
        .start_shared_demand(
            &f.owner.p,
            &f.policy,
            &demand.offer.demand_id,
            SharedDemandStartInput {
                demand_digest: demand.demand_digest,
                expected_control_revision: demand.offer.control_revision,
                start: attempts::start(&runtime, &stopped),
                retry: None,
                reoffers: false,
            },
            &matrix.gateway,
        )
        .await
        .unwrap();
    let activity = f
        .domain
        .record_shared_attempt_process(
            &f.owner.p,
            &f.policy,
            &next.command.command_id,
            attempts::result(
                &next,
                "qualified",
                next.command.budget_observation.observed_ledger_revision + 1,
            ),
        )
        .await
        .unwrap()
        .activity
        .unwrap();
    let followup = f
        .domain
        .poll_shared_work(&f.owner.p, &f.policy, activity.authority, &matrix.gateway)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(followup.event_id, event.event_id);
    assert_eq!(followup.body, "继续");
    assert_eq!(followup.thread_root, "$plain_pool_chat");

    f.domain
        .change_shared_run_control(
            &f.outsider.p,
            &f.policy,
            &assignment.id,
            intake_tests::change("pause_pool_chat", 1, "paused"),
            &matrix.gateway,
        )
        .await
        .unwrap();
    // A Stop ends the process while its lease still has time, and the record
    // says so: a rule of the database fenced it, the Agent was paused, and
    // the message it had been given never began.
    let fences = runtime_fence_records(&mut db, &assignment.id).await;
    let last = fences.last().expect("the Stop fenced a process");
    assert_eq!(last["cause"], "dependency", "{fences:?}");
    assert_eq!(last["facts"]["controlMode"], "paused");
    assert!(last["facts"]["leaseEndedMsAgo"].as_i64().unwrap() < 0);
    assert_eq!(last["facts"]["workNeverStarted"], 1);
    event.event_id = "$plain_pool_paused".into();
    f.domain
        .route_shared_event(&f.policy, &event, received(&mut db).await, &matrix.gateway)
        .await
        .unwrap();
    let history = f
        .domain
        .shared_intake_history(
            &f.outsider.p,
            &assignment.id,
            SharedIntakeQuery { after: None },
        )
        .await
        .unwrap();
    assert!(
        history
            .items
            .iter()
            .any(|r| r.event_id == event.event_id
                && r.reason.as_deref() == Some("paused_at_receipt"))
    );
    let resumed = f
        .domain
        .change_shared_run_control(
            &f.outsider.p,
            &f.policy,
            &assignment.id,
            intake_tests::change("resume_pool_chat", 2, "running"),
            &matrix.gateway,
        )
        .await
        .unwrap();
    assert_eq!(resumed.control.origin, "manager");
    let paused = f
        .domain
        .change_shared_run_control(
            &f.owner.p,
            &f.policy,
            &assignment.id,
            intake_tests::change("owner_pauses_pool_chat", 3, "paused"),
            &matrix.gateway,
        )
        .await
        .unwrap();
    assert_eq!(paused.control.origin, "executor_stop");
    assert!(
        f.domain
            .change_shared_run_control(
                &f.owner.p,
                &f.policy,
                &assignment.id,
                intake_tests::change("owner_cannot_resume_pool_chat", 4, "running"),
                &matrix.gateway
            )
            .await
            .is_err()
    );
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn pool_schema_upgrade_preserves_existing_capacity_and_rolls_back_atomically() {
    let source = std::env::var("HAGENCY_AGENT_TEST_DATABASE_URL").unwrap();
    let name = format!("pool_upgrade_{}", &crate::hash(&secret_token())[..16]);
    let mut control = AsyncPgConnection::establish(&source).await.unwrap();
    control
        .batch_execute(&format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    let mut url = url::Url::parse(&source).unwrap();
    url.set_path(&format!("/{name}"));
    let f = fixture_at(url.to_string()).await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    // Keep an existing grant and approved plan while testing the nullable schema.
    let mut policy = f.policy.clone();
    policy = policy.with_project_reservations(true);
    let f = Fixture { policy, ..f };
    let contribution = admitted(&f).await;
    let plan = approved_plan(&f, &contribution, &f.outsider.p).await;
    let input = grant_input(&f, &contribution, &f.outsider.p).await;
    let expected = serde_json::to_string(&input.receipt).unwrap();
    let grant = f
        .domain
        .publish_management_grant(&f.owner.p, &f.policy, &contribution.contribution.id, input)
        .await
        .unwrap();
    db.batch_execute(include_str!("management_shared_claude_down.sql"))
        .await
        .unwrap();
    db.batch_execute(include_str!("management_shared_context_v2_down.sql"))
        .await
        .unwrap();
    db.batch_execute(include_str!("management_pool_agents_remove_test.sql"))
        .await
        .unwrap();
    db.batch_execute("ALTER TABLE hagency_agent_v1.management_deployment DROP CONSTRAINT management_deployment_version_check;DROP TABLE IF EXISTS public.__diesel_schema_migrations; UPDATE hagency_agent_v1.management_deployment SET version=23;ALTER TABLE hagency_agent_v1.management_deployment ADD CONSTRAINT management_deployment_version_check CHECK(version=23);CREATE INDEX pool_agent_room_unique ON hagency_agent_v1.management_requests(id)").await.unwrap();
    assert!(
        DomainStore::open(&f.url, "example.test", "_hagency_test_")
            .await
            .is_err()
    );
    #[derive(QueryableByName)]
    struct Check {
        #[diesel(sql_type=Bool)]
        matched: bool,
    }
    assert!(sql_query("SELECT version=23 AND NOT EXISTS(SELECT 1 FROM information_schema.columns WHERE table_schema='hagency_agent_v1' AND table_name='management_agent_requests' AND column_name='pool_grant_id') AS matched FROM hagency_agent_v1.management_deployment").get_result::<Check>(&mut db).await.unwrap().matched);
    db.batch_execute("DROP INDEX hagency_agent_v1.pool_agent_room_unique")
        .await
        .unwrap();
    let upgraded = DomainStore::open(&f.url, "example.test", "_hagency_test_")
        .await
        .unwrap();
    #[derive(QueryableByName)]
    struct Raw {
        #[diesel(sql_type=Text)]
        value: String,
    }
    let raw = sql_query(
        "SELECT receipt AS value FROM hagency_agent_v1.management_resource_grants WHERE id=$1",
    )
    .bind::<Text, _>(&grant.id)
    .get_result::<Raw>(&mut db)
    .await
    .unwrap();
    assert_eq!(raw.value, expected);
    assert_eq!(
        upgraded
            .management_project(&f.outsider.p, &f.policy, &plan.id)
            .await
            .unwrap()
            .id,
        plan.id
    );
    drop(upgraded);
    drop(db);
    drop(f);
    control
        .batch_execute(&format!("DROP DATABASE {name} WITH (FORCE)"))
        .await
        .unwrap();
}

pub(super) async fn remove_migration(db: &mut AsyncPgConnection) {
    // ADR-193 amendment retry tables depend on the tables below.
    db.batch_execute("DROP TABLE IF EXISTS hagency_agent_v1.management_shared_demand_retry_starts,hagency_agent_v1.management_shared_demand_retries;DROP FUNCTION IF EXISTS hagency_agent_v1.validate_shared_demand_retry()").await.unwrap();
    work::remove_migration(db).await;

    db.batch_execute("DROP TRIGGER fence_shared_runtime ON hagency_agent_v1.management_shared_assignments;DROP TRIGGER exclude_shared_runtime_v1 ON hagency_agent_v1.management_agent_runtime_commands;DROP TABLE hagency_agent_v1.management_shared_activity_renewals,hagency_agent_v1.management_shared_process_receipts,hagency_agent_v1.management_shared_runtimes;DROP FUNCTION hagency_agent_v1.fence_shared_runtime(),hagency_agent_v1.exclude_shared_runtime_v1(),hagency_agent_v1.retain_shared_runtime(),hagency_agent_v1.validate_shared_runtime();ALTER TABLE hagency_agent_v1.management_deployment DROP CONSTRAINT management_deployment_version_check;DROP TABLE IF EXISTS public.__diesel_schema_migrations; UPDATE hagency_agent_v1.management_deployment SET version=11;ALTER TABLE hagency_agent_v1.management_deployment ADD CONSTRAINT management_deployment_version_check CHECK(version=11)").await.unwrap();
}
async fn prepared() -> (
    Fixture,
    ManagedAgentRequest,
    Actor,
    PendingManagedAssignment,
    MatrixFixture,
) {
    let (mut f, r, admin, a, m) = Box::pin(ready()).await;
    f.policy = f
        .policy
        .with_shared_execution(true)
        .with_shared_thread_context(true);
    (f, r, admin, a, m)
}
async fn shared_poll(f: &Fixture) -> SharedRuntimeDelivery {
    f.domain
        .poll_shared_runtime(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .unwrap()
}
async fn shared_poll_for_runtime(f: &Fixture, octos: bool) -> SharedRuntimeDelivery {
    if octos {
        f.domain
            .poll_shared_runtime_v5(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .unwrap()
    } else {
        shared_poll(f).await
    }
}
fn evidence(d: &SharedRuntimeDelivery, state: &str, revision: i64) -> SharedProcessInput {
    SharedProcessInput {
        command_digest: d.command_digest.clone(),
        token: d.token.clone(),
        receipt: SharedProcessReceipt {
            version: 1,
            observation_id: format!("{}_observation_{revision}", d.command.command_id),
            command_id: d.command.command_id.clone(),
            command_digest: d.command_digest.clone(),
            assignment_id: d.command.assignment_id.clone(),
            agent_reservation_id: d.command.agent_reservation_id.clone(),
            ledger_revision: revision,
            process_digest: Some("a".repeat(64)),
            state: state.into(),
            policy_digest: (state == "qualified").then(|| "b".repeat(64)),
        },
    }
}
async fn save(
    f: &Fixture,
    d: &SharedRuntimeDelivery,
    state: &str,
    revision: i64,
) -> crate::Result<SharedRuntimeAcknowledgement> {
    f.domain
        .record_shared_process(
            &f.owner.p,
            &f.policy,
            &d.command.command_id,
            evidence(d, state, revision),
        )
        .await
}
async fn history(f: &Fixture, d: &SharedRuntimeDelivery) -> SharedRuntimeDelivery {
    f.domain
        .recover_shared_runtime(
            &f.owner.p,
            &f.policy,
            &d.command.command_id,
            ManagedRuntimeRecoverInput {
                command_digest: d.command_digest.clone(),
                observation_id: None,
            },
        )
        .await
        .unwrap()
}
async fn qualify(f: &Fixture) -> (SharedRuntimeDelivery, SharedActivityLease) {
    let d = shared_poll(f).await;
    let activity = save(f, &d, "qualified", 200)
        .await
        .unwrap()
        .activity
        .unwrap();
    (d, activity)
}
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_runtime_requires_closed_policy_current_codex_and_real_matrix() {
    let (mut f, r, _admin, a) = Box::pin(prepared_matrix()).await;
    f.policy = f
        .policy
        .with_shared_execution(true)
        .with_shared_thread_context(true)
        .with_agent_runtime_provisioning(true);
    assert!(
        f.domain
            .poll_shared_runtime(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        f.domain
            .poll_shared_runtime(
                &f.owner.p,
                &f.policy.clone().with_shared_execution(false),
                ExecutorPollInput::default()
            )
            .await
            .is_err()
    );
    let m = matrix_fixture(&f, &r).await;
    permit(&f).await;
    f.domain
        .reconcile_managed_agent_matrix(&a.id, &m.gateway, &m.matrix, Some(&f.policy))
        .await
        .unwrap();
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("UPDATE hagency_agent_v1.management_contributions SET runtime='claude' WHERE id=(SELECT contribution_id FROM hagency_agent_v1.management_projects WHERE id=$1)").bind::<Text,_>(&r.project_id).execute(&mut db).await.unwrap();
    assert!(
        f.domain
            .poll_shared_runtime(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .is_none()
    );
    let (f, r, admin, _a, m) = Box::pin(prepared()).await;
    let d = shared_poll(&f).await;
    assert!(d.execution_allowed);
    assert!(!d.cleanup_allowed);
    assert_eq!(d.command.policy, SHARED_TEXT_POLICY);
    assert_eq!(d.command_digest, allocation_digest(&d.command).unwrap());
    assert!(
        f.domain
            .poll_managed_runtime(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .is_none()
    );
    for actor in [&f.outsider.p, &f.coordinator.p, &f.admin.p, &admin.p] {
        assert!(
            f.domain
                .poll_shared_runtime(actor, &f.policy, ExecutorPollInput::default())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            f.domain
                .record_shared_process(
                    actor,
                    &f.policy,
                    &d.command.command_id,
                    evidence(&d, "qualified", 200)
                )
                .await
                .is_err()
        );
    }
    let service = svc(&f, m.gateway.clone());
    let mut raw = serde_json::to_value(evidence(&d, "qualified", 200)).unwrap();
    raw["canExecute"] = json!(true);
    post(
        &service,
        &format!("shared-execution/runtime/{}/result", d.command.command_id),
        &f.owner.token,
        raw,
        StatusCode::BAD_REQUEST,
    )
    .await;
    let mut bad = evidence(&d, "qualified", 200);
    bad.receipt.assignment_id = "other_assignment".into();
    assert!(
        f.domain
            .record_shared_process(&f.owner.p, &f.policy, &d.command.command_id, bad)
            .await
            .is_err()
    );
    let ack = save(&f, &d, "qualified", 200).await.unwrap();
    assert!(ack.activity.is_some());
    let status = f
        .domain
        .shared_execution_status(&f.outsider.p, &f.policy, &r.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.state, "qualified");
    assert!(status.work_available);
    assert!(!status.capacity_released);
    assert!(status.recent_work.is_empty());
    assert!(
        f.domain
            .shared_execution_status(&admin.p, &f.policy, &r.id)
            .await
            .unwrap()
            .is_some()
    );
    for actor in [&f.owner.p, &f.admin.p, &f.coordinator.p] {
        assert!(
            f.domain
                .shared_execution_status(actor, &f.policy, &r.id)
                .await
                .is_err()
        );
    }
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    assert!(sql_query("SELECT a.state='suspended' AND a.execution_device_id IS NULL AND a.owner_user_id=$2 AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.bindings b WHERE b.agent_id=a.id) AS matched FROM hagency_agent_v1.agents a WHERE a.id=$1").bind::<Text,_>(&r.proposed_agent_id).bind::<Text,_>(&f.outsider.p.user_id).get_result::<Check>(&mut db).await.unwrap().matched);
}
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_runtime_v1_already_issued_is_never_replaced() {
    let (f, _r, _admin, _a, _m) = Box::pin(prepared()).await;
    let v1 = poll_runtime(&f).await;
    assert!(
        f.domain
            .poll_shared_runtime(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(poll_runtime(&f).await.command_digest, v1.command_digest);
}
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_runtime_historical_receipt_cannot_create_activity_or_respawn() {
    let (f, _r, _admin, _a, _m) = Box::pin(prepared()).await;
    let d = shared_poll(&f).await;
    let old = history(&f, &d).await;
    assert!(!old.execution_allowed);
    assert!(!old.cleanup_allowed);
    let ack = save(&f, &old, "qualified", 200).await.unwrap();
    assert!(ack.activity.is_none());
    assert_eq!(ack.state, "issued");
    let cleanup = shared_poll(&f).await;
    assert!(!cleanup.execution_allowed);
    assert!(!cleanup.cleanup_allowed);
    assert_eq!(cleanup.command_digest, d.command_digest);
    assert!(
        save(&f, &cleanup, "qualified", 200)
            .await
            .unwrap()
            .activity
            .is_none()
    );
    assert_eq!(
        save(&f, &cleanup, "stopped", 201).await.unwrap().state,
        "stopped"
    );
    assert!(save(&f, &cleanup, "qualified", 202).await.is_err());
    let old_execute = save(&f, &d, "qualified", 200).await.unwrap();
    assert_eq!(old_execute.state, "stopped");
    assert!(old_execute.activity.is_none());
    assert!(
        f.domain
            .poll_shared_runtime(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .is_none()
    );
    let recovered = history(&f, &d).await;
    assert_eq!(recovered.recorded.unwrap().state, "stopped");
}
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_runtime_receipt_and_renewal_replay_never_extend_or_reuse_old_authority() {
    let (f, _r, _admin, _a, m) = Box::pin(prepared()).await;
    let (d, first) = qualify(&f).await;
    let again = save(&f, &d, "qualified", 200)
        .await
        .unwrap()
        .activity
        .unwrap();
    assert_eq!(again.expires_at_ms, first.expires_at_ms);
    assert_eq!(again.authority.epoch, 1);
    let input = SharedActivityRenewInput {
        authority: again.authority.clone(),
        renewal_id: "renew_first".into(),
    };
    let renewed = f
        .domain
        .renew_shared_activity(&f.owner.p, &f.policy, input.clone(), &m.gateway)
        .await
        .unwrap();
    assert_eq!(renewed.authority.epoch, 2);
    let replay = f
        .domain
        .renew_shared_activity(&f.owner.p, &f.policy, input.clone(), &m.gateway)
        .await
        .unwrap();
    assert_eq!(replay.expires_at_ms, renewed.expires_at_ms);
    assert_eq!(replay.authority.epoch, 2);
    let mut changed = input.clone();
    changed.authority = renewed.authority.clone();
    assert!(
        f.domain
            .renew_shared_activity(&f.owner.p, &f.policy, changed, &m.gateway)
            .await
            .is_err()
    );
    let next = SharedActivityRenewInput {
        authority: renewed.authority.clone(),
        renewal_id: "renew_second".into(),
    };
    let next = f
        .domain
        .renew_shared_activity(&f.owner.p, &f.policy, next, &m.gateway)
        .await
        .unwrap();
    assert_eq!(next.authority.epoch, 3);
    assert!(
        f.domain
            .renew_shared_activity(&f.owner.p, &f.policy, input.clone(), &m.gateway)
            .await
            .is_err()
    );
    let reused = SharedActivityRenewInput {
        authority: next.authority.clone(),
        renewal_id: input.renewal_id,
    };
    assert!(
        f.domain
            .renew_shared_activity(&f.owner.p, &f.policy, reused, &m.gateway)
            .await
            .is_err()
    );
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query(
        "UPDATE hagency_agent_v1.management_shared_runtimes SET activity_until_ms=1 WHERE id=$1",
    )
    .bind::<Text, _>(&d.command.command_id)
    .execute(&mut db)
    .await
    .unwrap();
    let expired = SharedActivityRenewInput {
        authority: next.authority,
        renewal_id: "renew_expired".into(),
    };
    assert!(
        f.domain
            .renew_shared_activity(&f.owner.p, &f.policy, expired, &m.gateway)
            .await
            .is_err()
    );
    assert!(
        save(&f, &d, "qualified", 200)
            .await
            .unwrap()
            .activity
            .is_none()
    );
    let cleanup = shared_poll(&f).await;
    assert!(cleanup.cleanup_allowed);
    assert!(!cleanup.execution_allowed);
    // The fence says what ended the process: the service found its lease
    // over, and by how long.
    let fences = runtime_fence_records(&mut db, &d.command.assignment_id).await;
    assert_eq!(fences.len(), 1, "{fences:?}");
    assert_eq!(fences[0]["cause"], "service");
    assert_eq!(fences[0]["facts"]["stateBefore"], "qualified");
    assert_eq!(fences[0]["facts"]["stopped"], false);
    assert!(fences[0]["facts"]["leaseEndedMsAgo"].as_i64().unwrap() > 0);
    assert!(fences[0]["facts"]["startWindowEndedMsAgo"].is_null());
}
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_runtime_rechecks_matrix_and_revocation_after_network_await() {
    let (f, r, admin, _a, m) = Box::pin(prepared()).await;
    let (_d, activity) = qualify(&f).await;
    let started = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Semaphore::new(0));
    let data = m.states.clone();
    let entered = started.clone();
    let barrier = resume.clone();
    let gateway = Gateway::new(
        Arc::new(move |room| {
            let data = data.clone();
            let entered = entered.clone();
            let barrier = barrier.clone();
            Box::pin(async move {
                entered.notify_one();
                let _ = barrier.acquire().await;
                data.lock()
                    .unwrap()
                    .get(&room)
                    .cloned()
                    .ok_or(crate::Error::NotFound("missing"))
            })
        }),
        SERVICE.into(),
    );
    let input = SharedActivityRenewInput {
        authority: activity.authority,
        renewal_id: "renew_racing_revoke".into(),
    };
    let waiting = f
        .domain
        .renew_shared_activity(&f.owner.p, &f.policy, input, &gateway);
    let revoke_after = async {
        started.notified().await;
        revoke(&f, &r, &admin).await;
        resume.close();
    };
    let (result, _) = tokio::join!(waiting, revoke_after);
    assert!(result.is_err());
    let cleanup = shared_poll(&f).await;
    assert!(cleanup.cleanup_allowed);
    assert!(!cleanup.execution_allowed);
    let old = history(&f, &cleanup).await;
    assert!(!old.execution_allowed);
    assert!(!old.cleanup_allowed);
    let late = save(&f, &old, "qualified", 200).await.unwrap();
    assert!(late.activity.is_none());
    assert_eq!(late.state, "cleanup_pending");
}
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_runtime_generation_rotation_is_cleanup_only() {
    let (f, _r, _admin, _a, _m) = Box::pin(prepared()).await;
    let d = shared_poll(&f).await;
    let new = f
        .auth
        .register_device(
            &f.owner.session,
            RegisterDevice {
                installation_id: "macbook".into(),
                name: "Reauthorized".into(),
            },
            now_ms(),
        )
        .await
        .unwrap();
    let p = f
        .auth
        .authenticate(&new.token, now_ms(), true)
        .await
        .unwrap();
    assert!(save(&f, &d, "qualified", 200).await.is_err());
    let old = f
        .domain
        .recover_shared_runtime(
            &p,
            &f.policy,
            &d.command.command_id,
            ManagedRuntimeRecoverInput {
                command_digest: d.command_digest.clone(),
                observation_id: None,
            },
        )
        .await
        .unwrap();
    assert!(!old.execution_allowed);
    assert!(!old.cleanup_allowed);
    let ack = f
        .domain
        .record_shared_process(
            &p,
            &f.policy,
            &d.command.command_id,
            evidence(&old, "qualified", 200),
        )
        .await
        .unwrap();
    assert!(ack.activity.is_none());
    let cleanup = f
        .domain
        .poll_shared_runtime(&p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .unwrap();
    assert!(cleanup.cleanup_allowed);
    assert!(!cleanup.execution_allowed);
}
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_runtime_atomic_receipts_revoke_and_cross_protocol_collision() {
    let (f, r, admin, _a, _m) = Box::pin(prepared()).await;
    let d = shared_poll(&f).await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute("CREATE FUNCTION hagency_agent_v1.fixture_shared_reject() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN RAISE EXCEPTION 'fixture';END;$$;CREATE TRIGGER fixture_shared_reject BEFORE INSERT ON hagency_agent_v1.management_shared_process_receipts FOR EACH ROW EXECUTE FUNCTION hagency_agent_v1.fixture_shared_reject()").await.unwrap();
    assert!(save(&f, &d, "qualified", 200).await.is_err());
    assert!(sql_query("SELECT activity_epoch=0 AND state='issued' AS matched FROM hagency_agent_v1.management_shared_runtimes WHERE id=$1").bind::<Text,_>(&d.command.command_id).get_result::<Check>(&mut db).await.unwrap().matched);
    db.batch_execute("DROP TRIGGER fixture_shared_reject ON hagency_agent_v1.management_shared_process_receipts;DROP FUNCTION hagency_agent_v1.fixture_shared_reject()").await.unwrap();
    save(&f, &d, "qualified", 200).await.unwrap();
    let mut changed = evidence(&d, "qualified", 201);
    changed.receipt.process_digest = Some("c".repeat(64));
    assert!(
        f.domain
            .record_shared_process(&f.owner.p, &f.policy, &d.command.command_id, changed)
            .await
            .is_err()
    );
    db.batch_execute("CREATE FUNCTION hagency_agent_v1.fixture_shared_reject() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN IF NEW.permanent_fence THEN RAISE EXCEPTION 'fixture';END IF;RETURN NEW;END;$$;CREATE TRIGGER fixture_shared_reject BEFORE UPDATE ON hagency_agent_v1.management_shared_runtimes FOR EACH ROW EXECUTE FUNCTION hagency_agent_v1.fixture_shared_reject()").await.unwrap();
    assert!(
        f.domain
            .revoke_managed_agent_request(
                &admin.p,
                &f.policy,
                &r.id,
                RevokeInput {
                    command_id: "failed_revoke".into(),
                    expected_revision: r.revision
                }
            )
            .await
            .is_err()
    );
    assert!(sql_query("SELECT NOT permanent_fence AND activity_epoch=1 AS matched FROM hagency_agent_v1.management_shared_runtimes WHERE id=$1").bind::<Text,_>(&d.command.command_id).get_result::<Check>(&mut db).await.unwrap().matched);
    db.batch_execute("DROP TRIGGER fixture_shared_reject ON hagency_agent_v1.management_shared_runtimes;DROP FUNCTION hagency_agent_v1.fixture_shared_reject()").await.unwrap();
    revoke(&f, &r, &admin).await;
    let fence = poll(&f).await;
    let mut clash = fence_result(&fence, true);
    if let AgentExecutorReceipt::Fence(ref mut receipt) = clash.receipt {
        receipt.ledger_revision = 200;
        receipt.fence_revision = 200;
    }
    assert!(submit(&f, &fence, clash).await.is_err());
    let old = history(&f, &d).await;
    assert_eq!(
        save(&f, &old, "unknown", 201).await.unwrap().state,
        "cleanup_pending"
    );
    assert_eq!(
        save(&f, &old, "stopped", 202).await.unwrap().state,
        "stopped"
    );
    assert!(save(&f, &old, "qualified", 203).await.is_err());
    assert!(
        sql_query("DELETE FROM hagency_agent_v1.management_shared_runtimes WHERE id=$1")
            .bind::<Text, _>(&d.command.command_id)
            .execute(&mut db)
            .await
            .is_err()
    );
}
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_runtime_v11_migration_is_atomic_preserves_original_v1() {
    let (f, _r, _admin, a, _m) = Box::pin(prepared()).await;
    let original = poll_runtime(&f).await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    remove_migration(&mut db).await;
    db.batch_execute(
        "CREATE TABLE hagency_agent_v1.management_shared_process_receipts(dummy text)",
    )
    .await
    .unwrap();
    assert!(
        DomainStore::open(&f.url, "example.test", "_hagency_test_")
            .await
            .is_err()
    );
    assert!(sql_query("SELECT version=11 AND to_regclass('hagency_agent_v1.management_shared_runtimes') IS NULL AS matched FROM hagency_agent_v1.management_deployment").get_result::<Check>(&mut db).await.unwrap().matched);
    db.batch_execute("DROP TABLE hagency_agent_v1.management_shared_process_receipts")
        .await
        .unwrap();
    DomainStore::open(&f.url, "example.test", "_hagency_test_")
        .await
        .unwrap();
    let recovered = poll_runtime(&f).await;
    assert_eq!(
        allocation_digest(&original.command).unwrap(),
        allocation_digest(&recovered.command).unwrap()
    );
    assert_eq!(recovered.command.original().assignment_id, a.id);
    assert!(
        f.domain
            .poll_shared_runtime(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        sql_query("SELECT version=36 AS matched FROM hagency_agent_v1.management_deployment")
            .get_result::<Check>(&mut db)
            .await
            .unwrap()
            .matched
    );
}

#[test]
fn shared_execution_canonical_fixture_is_closed_and_keeps_original_reserve_bytes() {
    let f: Value = serde_json::from_str(include_str!(
        "../tests/fixtures/management-shared-execution-v1.json"
    ))
    .unwrap();
    let c: SharedRuntimeCommand = serde_json::from_value(f["command"].clone()).unwrap();
    c.validate("example.test").unwrap();
    assert_eq!(allocation_digest(&c).unwrap(), f["commandDigest"]);
    let r: SharedProcessReceipt = serde_json::from_value(f["receipt"].clone()).unwrap();
    r.validate_for(&c).unwrap();
    assert_eq!(allocation_digest(&r).unwrap(), f["receiptDigest"]);
    let v1: Value = serde_json::from_str(include_str!(
        "../tests/fixtures/management-agent-runtime-v1.json"
    ))
    .unwrap();
    assert_eq!(
        f["command"]["reserveCommand"],
        v1["provisionCommand"]["reserveCommand"]
    );
    let mut unknown = f["command"].clone();
    unknown["allowTools"] = json!(true);
    assert!(serde_json::from_value::<SharedRuntimeCommand>(unknown).is_err());
    let mut bad = c;
    bad.policy = "codex_no_tools_v1".into();
    assert!(bad.validate("example.test").is_err());
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_runtime_concurrent_poll_finite_issuance_and_changed_membership() {
    let (f, r, _admin, _a, m) = Box::pin(prepared()).await;
    let other = DomainStore::open(&f.url, "example.test", "_hagency_test_")
        .await
        .unwrap();
    let (left, right) = tokio::join!(
        f.domain
            .poll_shared_runtime(&f.owner.p, &f.policy, ExecutorPollInput::default()),
        other.poll_shared_runtime(&f.owner.p, &f.policy, ExecutorPollInput::default())
    );
    let left = left.unwrap().unwrap();
    let right = right.unwrap().unwrap();
    assert_eq!(left.command_digest, right.command_digest);
    assert_eq!(left.command.expires_at_ms, right.command.expires_at_ms);
    // Poll order is deliberately nondeterministic. Every original finite ticket
    // remains scoped and valid; later discovery cannot revoke an in-flight upload.
    let fresh = shared_poll(&f).await;
    assert_eq!(fresh.command_digest, left.command_digest);
    assert!(
        save(&f, &left, "qualified", 200)
            .await
            .unwrap()
            .activity
            .is_some()
    );
    assert!(
        save(&f, &right, "qualified", 200)
            .await
            .unwrap()
            .activity
            .is_some()
    );
    let activity = save(&f, &fresh, "qualified", 200)
        .await
        .unwrap()
        .activity
        .unwrap();
    let setup = f
        .domain
        .management_project_setup(&f.outsider.p, &f.policy, &r.project_id)
        .await
        .unwrap()
        .setup
        .unwrap();
    member(
        &mut m.states.lock().unwrap(),
        setup.room_id.as_ref().unwrap(),
        &f.outsider.p.mxid,
        "leave",
    );
    let input = SharedActivityRenewInput {
        authority: activity.authority,
        renewal_id: "renew_removed_member".into(),
    };
    assert!(
        f.domain
            .renew_shared_activity(&f.owner.p, &f.policy, input, &m.gateway)
            .await
            .is_err()
    );
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    assert!(sql_query("SELECT activity_epoch=1 AS matched FROM hagency_agent_v1.management_shared_runtimes WHERE id=$1").bind::<Text,_>(&right.command.command_id).get_result::<Check>(&mut db).await.unwrap().matched);
}
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_runtime_renewal_receipt_rollback_retains_original_lease() {
    let (f, _r, _admin, _a, m) = Box::pin(prepared()).await;
    let (d, activity) = qualify(&f).await;
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute("CREATE FUNCTION hagency_agent_v1.fixture_renew_reject() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN RAISE EXCEPTION 'fixture';END;$$;CREATE TRIGGER fixture_renew_reject BEFORE INSERT ON hagency_agent_v1.management_shared_activity_renewals FOR EACH ROW EXECUTE FUNCTION hagency_agent_v1.fixture_renew_reject()").await.unwrap();
    let input = SharedActivityRenewInput {
        authority: activity.authority,
        renewal_id: "rollback_renewal".into(),
    };
    assert!(
        f.domain
            .renew_shared_activity(&f.owner.p, &f.policy, input.clone(), &m.gateway)
            .await
            .is_err()
    );
    assert!(sql_query("SELECT activity_epoch=1 AND activity_until_ms=$2 AND last_renewal_id IS NULL AS matched FROM hagency_agent_v1.management_shared_runtimes WHERE id=$1").bind::<Text,_>(&d.command.command_id).bind::<BigInt,_>(activity.expires_at_ms).get_result::<Check>(&mut db).await.unwrap().matched);
    db.batch_execute("DROP TRIGGER fixture_renew_reject ON hagency_agent_v1.management_shared_activity_renewals;DROP FUNCTION hagency_agent_v1.fixture_renew_reject()").await.unwrap();
    assert_eq!(
        f.domain
            .renew_shared_activity(&f.owner.p, &f.policy, input, &m.gateway)
            .await
            .unwrap()
            .authority
            .epoch,
        2
    );
    assert!(
        sql_query(
            "DELETE FROM hagency_agent_v1.management_shared_activity_renewals WHERE runtime_id=$1"
        )
        .bind::<Text, _>(&d.command.command_id)
        .execute(&mut db)
        .await
        .is_err()
    );
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_runtime_http_qualify_renew_and_recover_distinguish_execution() {
    let (f, _r, _admin, _a, m) = Box::pin(prepared()).await;
    let s = svc(&f, m.gateway.clone());
    let reply = post(
        &s,
        "shared-execution/runtime/poll",
        &f.owner.token,
        json!({}),
        StatusCode::OK,
    )
    .await;
    let d: SharedRuntimeDelivery = serde_json::from_value(reply["delivery"].clone()).unwrap();
    assert!(d.execution_allowed);
    let ack = post(
        &s,
        &format!("shared-execution/runtime/{}/result", d.command.command_id),
        &f.owner.token,
        serde_json::to_value(evidence(&d, "qualified", 200)).unwrap(),
        StatusCode::OK,
    )
    .await;
    let mut ack = ack;
    ack.as_object_mut().unwrap().remove("observedAtMs");
    let ack: SharedRuntimeAcknowledgement = serde_json::from_value(ack).unwrap();
    let lease = ack.activity.unwrap();
    let input = SharedActivityRenewInput {
        authority: lease.authority,
        renewal_id: "http_renewal".into(),
    };
    let renewed = post(
        &s,
        "shared-execution/activity/renew",
        &f.owner.token,
        serde_json::to_value(input.clone()).unwrap(),
        StatusCode::OK,
    )
    .await;
    let lease: SharedActivityLease = serde_json::from_value(renewed["activity"].clone()).unwrap();
    assert_eq!(lease.authority.epoch, 2);
    let replay = post(
        &s,
        "shared-execution/activity/renew",
        &f.owner.token,
        serde_json::to_value(input).unwrap(),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        replay["activity"]["expiresAtMs"],
        renewed["activity"]["expiresAtMs"]
    );
    let recovered = post(
        &s,
        &format!("shared-execution/runtime/{}/recover", d.command.command_id),
        &f.owner.token,
        json!({"commandDigest":d.command_digest,"observationId":null}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(recovered["delivery"]["executionAllowed"], false);
    assert_eq!(recovered["delivery"]["cleanupAllowed"], false);
    assert_eq!(recovered["delivery"]["recorded"]["state"], "qualified");
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_runtime_initial_deadline_is_permanent_and_recovery_retains_late_evidence() {
    let (f, _r, _admin, _a, _m) = Box::pin(prepared()).await;
    let d = shared_poll(&f).await;
    tokio::time::sleep(std::time::Duration::from_millis(
        (d.command.expires_at_ms - now_ms() + 30).max(1) as u64,
    ))
    .await;
    assert!(save(&f, &d, "qualified", 200).await.is_err());
    let cleanup = shared_poll(&f).await;
    assert_eq!(cleanup.command_digest, d.command_digest);
    assert!(cleanup.cleanup_allowed);
    assert!(!cleanup.execution_allowed);
    let late = save(&f, &cleanup, "qualified", 200).await.unwrap();
    assert!(late.activity.is_none());
    assert_eq!(late.state, "cleanup_pending");
    let old = history(&f, &d).await;
    assert_eq!(old.recorded.as_ref().unwrap().ledger_revision, 200);
    assert!(!old.execution_allowed);
    assert!(!old.cleanup_allowed);
    assert_eq!(
        save(&f, &old, "stopped", 201).await.unwrap().state,
        "stopped"
    );
    assert!(
        f.domain
            .poll_shared_runtime(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_runtime_sql_guards_prevent_both_directions_of_legacy_rebinding() {
    let (f, _r, _admin, _a, _m) = Box::pin(prepared()).await;
    let d = shared_poll(&f).await;
    let mut legacy = serde_json::to_value(&d.command).unwrap();
    legacy["commandId"] = json!("forbidden_metadata_provision");
    legacy["capability"] = json!(crate::management_agent_runtime_types::AGENT_RUNTIME_CAPABILITY);
    legacy["operation"] = json!("agent.runtime.provision");
    legacy["policy"] = json!("codex_no_tools_v1");
    let c: ManagedRuntimeProvisionCommand = serde_json::from_value(legacy).unwrap();
    c.validate("example.test").unwrap();
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    assert!(sql_query("INSERT INTO hagency_agent_v1.management_agent_runtime_commands(id,assignment_id,operation,created_at_ms,payload,digest,expires_at_ms) VALUES($1,$2,'agent.runtime.provision',$3,$4,$5,$6)").bind::<Text,_>(&c.command_id).bind::<Text,_>(&c.assignment_id).bind::<BigInt,_>(c.issued_at_ms).bind::<Text,_>(serde_json::to_string(&c).unwrap()).bind::<Text,_>(allocation_digest(&c).unwrap()).bind::<BigInt,_>(c.expires_at_ms).execute(&mut db).await.is_err());
    let (f, _r, _admin, _a, _m) = Box::pin(prepared()).await;
    let d = poll_runtime(&f).await;
    let mut shared = serde_json::to_value(d.command.original()).unwrap();
    shared["commandId"] = json!("forbidden_shared_provision");
    shared["capability"] = json!(SHARED_EXECUTION_CAPABILITY);
    shared["operation"] = json!("agent.execution.provision");
    shared["policy"] = json!(SHARED_TEXT_POLICY);
    let c: SharedRuntimeCommand = serde_json::from_value(shared).unwrap();
    c.validate("example.test").unwrap();
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    assert!(sql_query("INSERT INTO hagency_agent_v1.management_shared_runtimes(id,assignment_id,created_at_ms,payload,digest,expires_at_ms) VALUES($1,$2,$3,$4,$5,$6)").bind::<Text,_>(&c.command_id).bind::<Text,_>(&c.assignment_id).bind::<BigInt,_>(c.issued_at_ms).bind::<Text,_>(serde_json::to_string(&c).unwrap()).bind::<Text,_>(allocation_digest(&c).unwrap()).bind::<BigInt,_>(c.expires_at_ms).execute(&mut db).await.is_err());
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_runtime_discovery_rotates_three_agents_without_polling_healthy_processes() {
    let (f, first, admin, first_assignment, m) = Box::pin(prepared()).await;
    let (first_runtime, _activity) = qualify(&f).await;
    let (_second, second_assignment) =
        Box::pin(work::another_assignment(&f, &first, &admin, &m, 2)).await;
    // An existing qualified process must not shadow a different approved agent.
    let second_runtime = shared_poll(&f).await;
    assert_eq!(second_runtime.command.assignment_id, second_assignment.id);
    assert_ne!(second_runtime.command_digest, first_runtime.command_digest);
    save(&f, &second_runtime, "qualified", 301).await.unwrap();
    assert!(
        f.domain
            .poll_shared_runtime(&f.owner.p, &f.policy, ExecutorPollInput::default())
            .await
            .unwrap()
            .is_none()
    );

    // Unknown original-process cleanup remains actionable, not an excuse to
    // respawn it. Discovery of another agent must still make bounded progress.
    let original = history(&f, &first_runtime).await;
    save(&f, &original, "unknown", 302).await.unwrap();
    let cleanup = shared_poll(&f).await;
    assert_eq!(cleanup.command.assignment_id, first_assignment.id);
    assert!(cleanup.cleanup_allowed && !cleanup.execution_allowed);
    let (_third, third_assignment) =
        Box::pin(work::another_assignment(&f, &first, &admin, &m, 3)).await;
    let third_runtime = f
        .domain
        .poll_shared_runtime(
            &f.owner.p,
            &f.policy,
            ExecutorPollInput {
                after: Some(cleanup.command.command_id.clone()),
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(third_runtime.command.assignment_id, third_assignment.id);
    assert!(third_runtime.execution_allowed && !third_runtime.cleanup_allowed);
    let cleanup_again = f
        .domain
        .poll_shared_runtime(
            &f.owner.p,
            &f.policy,
            ExecutorPollInput {
                after: Some(third_runtime.command.command_id.clone()),
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cleanup_again.command_digest, first_runtime.command_digest);
    assert!(cleanup_again.cleanup_allowed && !cleanup_again.execution_allowed);
    save(&f, &third_runtime, "qualified", 401).await.unwrap();
    save(&f, &cleanup_again, "stopped", 402).await.unwrap();
    assert!(
        f.domain
            .poll_shared_runtime(
                &f.owner.p,
                &f.policy,
                ExecutorPollInput {
                    after: Some(cleanup_again.command.command_id.clone()),
                }
            )
            .await
            .unwrap()
            .is_none()
    );
    let recovered = history(&f, &first_runtime).await;
    assert!(!recovered.execution_allowed && !recovered.cleanup_allowed);
    assert_eq!(recovered.recorded.unwrap().state, "stopped");
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    assert!(sql_query("SELECT count(*)=3 AND count(DISTINCT r.assignment_id)=3 AS matched FROM hagency_agent_v1.management_shared_runtimes r JOIN hagency_agent_v1.management_shared_assignments a ON a.id=r.assignment_id WHERE a.executor_owner_user_id=$1 AND a.executor_device_id=$2")
        .bind::<Text,_>(&f.owner.p.user_id).bind::<Text,_>(f.owner.p.device_id.as_ref().unwrap())
        .get_result::<Check>(&mut db).await.unwrap().matched);
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn pool_owner_direct_funding_is_atomic_idempotent_and_owner_only() {
    use crate::management_agent_budget_types::*;
    let (mut f, request, ..) = Box::pin(prepared_pool(true)).await;
    f.policy = f.policy.with_agent_budget_deltas(true);
    let b = f
        .domain
        .agent_budget(&f.owner.p, &f.policy, &request.id)
        .await
        .unwrap();
    assert!(!b.can_request && b.can_owner_fund && b.can_owner_fund_direct);
    assert!(
        f.domain
            .agent_budget(&f.admin.p, &f.policy, &request.id)
            .await
            .is_err()
    );
    let input = RequestAgentTopUp {
        approve_immediately: true,
        owner_funded: true,
        command_id: "pool_topup_request".into(),
        expected_request_revision: b.request_revision,
        expected_assignment_generation: b.assignment_generation,
        expected_budget_revision: b.budget_revision,
        expected_budget_digest: b.budget_digest,
        add_tokens: 2000000,
        purpose: "Continue the same pool Agent".into(),
    };
    assert!(
        f.domain
            .request_agent_topup(&f.outsider.p, &f.policy, &request.id, input.clone())
            .await
            .is_err()
    );
    assert!(
        f.domain
            .request_agent_topup(&f.admin.p, &f.policy, &request.id, input.clone())
            .await
            .is_err()
    );
    let mut delegated = input.clone();
    delegated.owner_funded = false;
    assert!(
        f.domain
            .request_agent_topup(&f.outsider.p, &f.policy, &request.id, delegated)
            .await
            .is_err()
    );
    let mut stale = input.clone();
    stale.expected_budget_revision += 1;
    assert!(
        f.domain
            .request_agent_topup(&f.owner.p, &f.policy, &request.id, stale)
            .await
            .is_err()
    );
    let result = f
        .domain
        .request_agent_topup(&f.owner.p, &f.policy, &request.id, input.clone())
        .await
        .unwrap();
    assert_eq!(result.receipt.applied_revision, 1);
    let top = result.top_up;
    assert_eq!((top.state.as_str(), top.revision), ("approved", 2));
    assert!(top.owner_funded && !top.can_decide);
    let replay = f
        .domain
        .request_agent_topup(&f.owner.p, &f.policy, &request.id, input.clone())
        .await
        .unwrap();
    assert_eq!(replay.top_up.id, top.id);
    assert_eq!(replay.top_up.executor_command_id, top.executor_command_id);
    let mut changed = input.clone();
    changed.add_tokens += 1;
    assert!(
        f.domain
            .request_agent_topup(&f.owner.p, &f.policy, &request.id, changed)
            .await
            .is_err()
    );
    let d = f
        .domain
        .poll_agent_budget(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .unwrap();
    assert!(d.application_allowed);
    let c = &d.command;
    assert!(c.owner_funded && c.version == 2);
    assert!(
        c.add_tokens
            > c.reserve_command
                .pool_grant
                .as_ref()
                .unwrap()
                .allocated_tokens
    );
    assert_eq!(c.approving_administrator_mxid, f.owner.p.mxid);
    assert_eq!(c.reserve_command.requested_tokens, 100);
    let mut forged = c.clone();
    forged.approving_administrator_mxid = f.outsider.p.mxid.clone();
    assert!(forged.validate("test.local").is_err());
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
        budget_revision: 2,
        budget_digest: next_budget_digest(c, 200).unwrap(),
        previous_ceiling_tokens: 100,
        applied_delta_tokens: 2000000,
        effective_ceiling_tokens: 2000100,
        ledger_revision: 200,
        period_key: c.reserve_command.period_key.clone(),
        reason: None,
    };
    f.domain
        .record_agent_budget(
            &f.owner.p,
            &c.command_id,
            AgentBudgetResult {
                command_digest: d.command_digest,
                token: d.token,
                receipt,
            },
        )
        .await
        .unwrap();
    let b = f
        .domain
        .agent_budget(&f.outsider.p, &f.policy, &request.id)
        .await
        .unwrap();
    assert_eq!(
        (
            b.original_ceiling_tokens,
            b.effective_ceiling_tokens,
            b.budget_revision
        ),
        (100, 2000100, 2)
    );
    let replay = f
        .domain
        .request_agent_topup(&f.owner.p, &f.policy, &request.id, input)
        .await
        .unwrap();
    assert_eq!(replay.top_up.native_state, "applied");
    assert_eq!(replay.top_up.executor_command_id, top.executor_command_id);
    assert_eq!(
        f.domain
            .pool_agent_request(&f.outsider.p, &request.id)
            .await
            .unwrap()
            .requested_tokens,
        100
    );
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn encrypted_pool_intake_requires_assigned_executor_before_any_model_work() {
    let (f, request, assignment, matrix) = Box::pin(prepared_pool(true)).await;
    matrix.states.lock().unwrap().get_mut(&request.room_id).unwrap().push(json!({"type":"m.room.encryption","state_key":"","content":{"algorithm":"m.megolm.v1.aes-sha2"}}));
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    // Encrypted ingress is stamped by the host clock, not PostgreSQL's rounded
    // millisecond clock, which can be one millisecond ahead of the source clock.
    let received = crate::api::now_ms();
    let event = crate::transport::RoutedEvent {
        event_id: "$encrypted_pool".into(),
        room_id: request.room_id.clone(),
        sender_mxid: f.outsider.p.mxid.clone(),
        body: String::new(),
        mentioned_mxids: Default::default(),
        thread_root: None,
        encrypted: true,
        is_edit: false,
    };
    f.domain
        .route_shared_event(&f.policy, &event, received, &matrix.gateway)
        .await
        .unwrap();
    assert!(sql_query("SELECT NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_intake) AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_work) AS matched").get_result::<Check>(&mut db).await.unwrap().matched);
    let poll = f.domain.shared_crypto_poll(&f.owner.p, None).await.unwrap();
    assert_eq!(poll["scopes"][0]["events"][0]["event_id"], event.event_id);
    assert_eq!(
        f.domain
            .shared_crypto_poll(&f.outsider.p, None)
            .await
            .unwrap()["scopes"],
        json!([])
    );
    let input = json!({"assignmentId":assignment.id,"eventId":event.event_id,"addressed":true,"threadRoot":null});
    assert!(
        f.domain
            .shared_crypto_confirm(
                &f.outsider.p,
                serde_json::from_value(input.clone()).unwrap(),
                &matrix.gateway
            )
            .await
            .is_err()
    );
    for _ in 0..2 {
        f.domain
            .shared_crypto_confirm(
                &f.owner.p,
                serde_json::from_value(input.clone()).unwrap(),
                &matrix.gateway,
            )
            .await
            .unwrap();
    }
    let rows = f
        .domain
        .shared_intake_history(
            &f.outsider.p,
            &assignment.id,
            crate::management_shared_intake_types::SharedIntakeQuery { after: None },
        )
        .await
        .unwrap();
    assert_eq!(rows.items.len(), 1);
    assert_eq!(rows.items[0].state, "pending");
    let mut changed = input.clone();
    changed["threadRoot"] = json!("$different_thread");
    assert!(
        f.domain
            .shared_crypto_confirm(
                &f.owner.p,
                serde_json::from_value(changed).unwrap(),
                &matrix.gateway
            )
            .await
            .is_err()
    );
    assert!(
        sql_query(
            "SELECT NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_work) AS matched"
        )
        .get_result::<Check>(&mut db)
        .await
        .unwrap()
        .matched
    );
    let mut unrelated = event.clone();
    unrelated.event_id = "$unrelated".into();
    f.domain
        .route_shared_event(&f.policy, &unrelated, received, &matrix.gateway)
        .await
        .unwrap();
    let no = json!({"assignmentId":assignment.id,"eventId":unrelated.event_id,"addressed":false});
    f.domain
        .shared_crypto_confirm(
            &f.owner.p,
            serde_json::from_value(no).unwrap(),
            &matrix.gateway,
        )
        .await
        .unwrap();
    assert_eq!(
        f.domain
            .shared_intake_history(
                &f.outsider.p,
                &assignment.id,
                crate::management_shared_intake_types::SharedIntakeQuery { after: None }
            )
            .await
            .unwrap()
            .items
            .len(),
        1
    );
    let puppet = poll["scopes"][0]["puppetMxid"].as_str().unwrap();
    sql_query("INSERT INTO hagency_agent_v1.executor_matrix_devices VALUES($1,$2,'HAGE2EETEST',$3,$4,'shared',false)").bind::<Text,_>(&assignment.id).bind::<Text,_>(puppet).bind::<Text,_>(f.owner.p.device_id.as_deref().unwrap()).bind::<BigInt,_>(f.owner.p.device_generation.unwrap()).execute(&mut db).await.unwrap();
    // Arrange natural expiry, not the separate explicit-shortening revocation.
    db.batch_execute("ALTER TABLE hagency_agent_v1.sessions DISABLE TRIGGER USER")
        .await
        .unwrap();
    sql_query("UPDATE hagency_agent_v1.sessions SET valid_until_ms=1 WHERE id=(SELECT session_id FROM hagency_agent_v1.devices WHERE id=$1)")
        .bind::<Text,_>(f.owner.p.device_id.as_deref().unwrap()).execute(&mut db).await.unwrap();
    db.batch_execute("ALTER TABLE hagency_agent_v1.sessions ENABLE TRIGGER USER")
        .await
        .unwrap();
    assert!(
        f.domain
            .pool_agent_request(&f.outsider.p, &request.id)
            .await
            .unwrap()
            .blocking_reason
            .is_some()
    );
    assert!(f.domain.shared_crypto_poll(&f.owner.p, None).await.is_err());
    let before = matrix.calls.lock().unwrap().len();
    f.domain
        .revoke_shared_crypto_devices(&matrix.matrix)
        .await
        .unwrap();
    assert_eq!(matrix.calls.lock().unwrap().len(), before);
    assert_eq!(
        crate::executor_matrix_device::select(
            &mut db,
            &assignment.id,
            f.owner.p.device_id.as_deref().unwrap(),
            f.owner.p.device_generation.unwrap(),
            "HAGE2EETEST"
        )
        .await
        .unwrap(),
        "HAGE2EETEST"
    );
    sql_query("UPDATE hagency_agent_v1.sessions SET valid_until_ms=$2 WHERE id=(SELECT session_id FROM hagency_agent_v1.devices WHERE id=$1)")
        .bind::<Text,_>(f.owner.p.device_id.as_deref().unwrap()).bind::<BigInt,_>(received+3600000).execute(&mut db).await.unwrap();
    f.domain
        .revoke_shared_crypto_devices(&matrix.matrix)
        .await
        .unwrap();
    assert_eq!(matrix.calls.lock().unwrap().len(), before);
    f.domain
        .stop_pool_agent(
            &f.owner.p,
            &request.id,
            RevokeInput {
                command_id: "encrypted_pool_stop".into(),
                expected_revision: 2,
            },
        )
        .await
        .unwrap();
    let unavailable = crate::matrix_client::MatrixClient::new(
        url::Url::parse("http://127.0.0.1:1").unwrap(),
        "test-only".into(),
        "test.local".into(),
    )
    .unwrap();
    assert!(
        f.domain
            .revoke_shared_crypto_devices(&unavailable)
            .await
            .is_err()
    );
    assert_ne!(
        crate::executor_matrix_device::select(
            &mut db,
            &assignment.id,
            f.owner.p.device_id.as_deref().unwrap(),
            f.owner.p.device_generation.unwrap(),
            "HAGE2EETEST"
        )
        .await
        .unwrap(),
        "HAGE2EETEST"
    );
    f.domain
        .revoke_shared_crypto_devices(&matrix.matrix)
        .await
        .unwrap();
    assert_eq!(
        matrix
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.ends_with("/logout"))
            .count(),
        1
    );
    f.domain
        .revoke_shared_crypto_devices(&matrix.matrix)
        .await
        .unwrap();
    assert_eq!(
        matrix
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.ends_with("/logout"))
            .count(),
        1
    );

    let fresh = crate::executor_matrix_device::select(
        &mut db,
        &assignment.id,
        f.owner.p.device_id.as_deref().unwrap(),
        f.owner.p.device_generation.unwrap(),
        "HAGE2EETEST",
    )
    .await
    .unwrap();
    assert_ne!(fresh, "HAGE2EETEST");
    sql_query("INSERT INTO hagency_agent_v1.executor_matrix_devices VALUES($1,$2,$3,$4,$5,'shared',false)").bind::<Text,_>(&assignment.id).bind::<Text,_>(puppet).bind::<Text,_>(&fresh).bind::<Text,_>(f.owner.p.device_id.as_deref().unwrap()).bind::<BigInt,_>(f.owner.p.device_generation.unwrap()).execute(&mut db).await.unwrap();
    assert_eq!(
        crate::executor_matrix_device::select(
            &mut db,
            &assignment.id,
            f.owner.p.device_id.as_deref().unwrap(),
            f.owner.p.device_generation.unwrap(),
            "HAGE2EETEST"
        )
        .await
        .unwrap(),
        fresh
    );

    assert_eq!(
        f.domain.shared_crypto_poll(&f.owner.p, None).await.unwrap()["scopes"],
        json!([])
    );
    assert!(
        f.domain
            .shared_crypto_confirm(
                &f.owner.p,
                serde_json::from_value(input).unwrap(),
                &matrix.gateway
            )
            .await
            .is_err()
    );
}

#[path = "shared_rooms_tests.rs"]
mod room_tests;

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn recurring_initial_command_requires_native_no_issue_proof_before_retry() {
    initial_command_no_issue_proof(None).await;
}
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn split_pool_limits_initial_command_requires_native_no_issue_proof_before_retry() {
    initial_command_no_issue_proof(Some(100000)).await;
}
/// The grant format River's pools use since publication-first: without this
/// the first command of such an Agent, once missed, could never be retired.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn pool_policy_grant_initial_command_requires_native_no_issue_proof_before_retry() {
    initial_command_no_issue_proof_for(Some(100000), true, false).await;
}
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn octos_pool_policy_first_command_waits_and_accepts_no_issue_proof() {
    initial_command_no_issue_proof_for(Some(100000), true, true).await;
}
async fn initial_command_no_issue_proof(cap: Option<i64>) {
    initial_command_no_issue_proof_for(cap, false, false).await;
}
async fn initial_command_no_issue_proof_for(cap: Option<i64>, pool_policy: bool, octos: bool) {
    let (f, request, assignment, matrix) = prepared_pool_terms(true, true, cap, pool_policy).await;
    if octos {
        let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
        sql_query("UPDATE hagency_agent_v1.management_contributions SET runtime='octos' WHERE id=(SELECT pool_contribution_id FROM hagency_agent_v1.management_agent_requests WHERE id=$1)")
            .bind::<Text, _>(&request.id).execute(&mut db).await.unwrap();
    }
    let queued = crate::transport::RoutedEvent {
        event_id: "$before-first-process".into(),
        room_id: request.room_id.clone(),
        sender_mxid: f.outsider.p.mxid.clone(),
        body: "Hello after startup".into(),
        mentioned_mxids: Default::default(),
        thread_root: None,
        encrypted: false,
        is_edit: false,
    };
    f.domain
        .route_shared_event(&f.policy, &queued, now_ms(), &matrix.gateway)
        .await
        .unwrap();
    let first = shared_poll_for_runtime(&f, octos).await;
    assert!(first.execution_allowed);
    // The executor also asks for demands while its first command has not
    // started. On River this pinned the waiting message to that command, and
    // the message ended as head_changed when the command was replaced.
    let early = if octos {
        f.domain
            .poll_shared_demand_v5(&f.owner.p, &f.policy, Default::default())
            .await
            .unwrap()
    } else {
        f.domain
            .poll_shared_demand(&f.owner.p, &f.policy, Default::default())
            .await
            .unwrap()
    };
    assert!(
        early.demand.is_none(),
        "no demand names a first command that has not started"
    );
    assert_eq!(
        first
            .command
            .reserve_command
            .pool_grant
            .as_ref()
            .unwrap()
            .version,
        if pool_policy {
            6
        } else if cap.is_some() {
            5
        } else {
            4
        }
    );
    let mut proof = evidence(&first, "not_started", 101);
    proof.receipt.process_digest = None;
    assert!(
        f.domain
            .record_shared_process(
                &f.owner.p,
                &f.policy,
                &first.command.command_id,
                proof.clone()
            )
            .await
            .is_err(),
        "execute ticket cannot retire a command before its deadline"
    );
    // Result-ticket deletion is protected by PostgreSQL's real clock, so this
    // end-to-end deadline test waits for the actual one-shot lease to expire.
    tokio::time::sleep(std::time::Duration::from_millis(
        (first.command.expires_at_ms - now_ms() + 30).max(1) as u64,
    ))
    .await;
    let cleanup = shared_poll_for_runtime(&f, octos).await;
    assert_eq!(cleanup.command.command_id, first.command.command_id);
    assert!(!cleanup.execution_allowed && cleanup.cleanup_allowed);
    proof.token = cleanup.token.clone();
    let ack = f
        .domain
        .record_shared_process(
            &f.owner.p,
            &f.policy,
            &first.command.command_id,
            proof.clone(),
        )
        .await
        .unwrap();
    assert_eq!(ack.state, "stopped");
    assert!(ack.activity.is_none());
    assert_eq!(
        f.domain
            .record_shared_process(&f.owner.p, &f.policy, &first.command.command_id, proof)
            .await
            .unwrap()
            .receipt_digest,
        ack.receipt_digest
    );
    // Clock rollback cannot reactivate the tombstoned command or its ticket.
    f.domain
        .set_management_test_clock(first.command.issued_at_ms + 1)
        .await
        .unwrap();
    let old = history(&f, &first).await;
    assert!(!old.execution_allowed && !old.cleanup_allowed);
    assert_eq!(old.recorded.as_ref().unwrap().state, "not_started");
    assert!(save(&f, &old, "qualified", 102).await.is_err());
    f.domain.reset_management_test_clock().await.unwrap();
    f.domain
        .reconcile_managed_agent_matrix(
            &assignment.id,
            &matrix.gateway,
            &matrix.matrix,
            Some(&f.policy),
        )
        .await
        .unwrap();
    let second = shared_poll_for_runtime(&f, octos).await;
    assert!(second.execution_allowed);
    assert_ne!(second.command.command_id, first.command.command_id);
    assert_eq!(second.command.assignment_id, assignment.id);
    assert_eq!(
        second.command.reserve_command_digest,
        first.command.reserve_command_digest
    );
    let running = save(&f, &second, "qualified", 103).await.unwrap();
    let activity = running.activity.unwrap();
    let queued_work = f
        .domain
        .poll_shared_work(&f.owner.p, &f.policy, activity.authority, &matrix.gateway)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        queued_work.event_id, queued.event_id,
        "queued first message survives never-started recovery"
    );
    let mut impossible = evidence(&second, "not_started", 104);
    impossible.receipt.process_digest = None;
    assert!(
        f.domain
            .record_shared_process(
                &f.owner.p,
                &f.policy,
                &second.command.command_id,
                impossible
            )
            .await
            .is_err(),
        "actual or unknown issuance cannot be reset as never started"
    );
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    assert!(
        sql_query(
            "UPDATE hagency_agent_v1.management_shared_runtimes SET issuance_void=false WHERE id=$1"
        )
        .bind::<Text, _>(&first.command.command_id)
        .execute(&mut db)
        .await
        .is_err(),
        "proof and fence cannot be erased"
    );
    assert!(
        history(&f, &first).await.recorded.is_some(),
        "old command remains recoverable after replacement"
    );
}

#[test]
fn shared_claude_root_cannot_relabel_legacy_codex_or_broaden_owner_policy() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../tests/fixtures/management-shared-execution-v1.json"
    ))
    .unwrap();
    let original: SharedRuntimeCommand =
        serde_json::from_value(fixture["command"].clone()).unwrap();
    let mut claude = original.clone();
    claude.version = 4;
    claude.capability = SHARED_CLAUDE_CAPABILITY.into();
    claude.policy = SHARED_CLAUDE_POLICY.into();
    claude.validate("example.test").unwrap();
    assert_eq!(claude.runtime().unwrap(), "claude");
    assert_eq!(
        claude.execution_policy(true, Some("standard")).unwrap(),
        "claude_tools_standard_web_v1"
    );
    assert!(claude.execution_policy(true, Some("arbitrary")).is_err());
    assert_ne!(
        allocation_digest(&claude).unwrap(),
        fixture["commandDigest"]
    );
    assert_eq!(
        allocation_digest(&original).unwrap(),
        fixture["commandDigest"]
    );
    assert_eq!(
        allocation_digest(&claude.reserve_command).unwrap(),
        original.reserve_command_digest
    );
    for field in ["version", "capability", "policy"] {
        let mut mixed = serde_json::to_value(&claude).unwrap();
        mixed[field] = fixture["command"][field].clone();
        assert!(
            serde_json::from_value::<SharedRuntimeCommand>(mixed)
                .unwrap()
                .validate("example.test")
                .is_err(),
            "{field}"
        );
    }
}

#[test]
fn shared_octos_root_has_a_distinct_closed_policy() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../tests/fixtures/management-shared-execution-v1.json"
    ))
    .unwrap();
    let original: SharedRuntimeCommand =
        serde_json::from_value(fixture["command"].clone()).unwrap();
    let mut octos = original.clone();
    octos.version = 5;
    octos.capability = SHARED_OCTOS_CAPABILITY.into();
    octos.policy = SHARED_OCTOS_POLICY.into();
    octos.validate("example.test").unwrap();
    assert_eq!(octos.runtime().unwrap(), "octos");
    assert_eq!(
        octos.execution_policy(false, None).unwrap(),
        SHARED_OCTOS_POLICY
    );
    assert_eq!(
        octos.execution_policy(true, None).unwrap(),
        "octos_text_live_web_v1"
    );
    assert_eq!(
        octos.execution_policy(false, Some("standard")).unwrap(),
        "octos_tools_standard_v1"
    );
    assert_eq!(
        octos.execution_policy(true, Some("yolo")).unwrap(),
        "octos_tools_yolo_web_v1"
    );
    assert!(octos.execution_policy(false, Some("arbitrary")).is_err());
    for field in ["version", "capability", "policy"] {
        let mut mixed = serde_json::to_value(&octos).unwrap();
        mixed[field] = fixture["command"][field].clone();
        assert!(
            serde_json::from_value::<SharedRuntimeCommand>(mixed)
                .unwrap()
                .validate("example.test")
                .is_err()
        );
    }
    assert_eq!(
        allocation_digest(&original).unwrap(),
        fixture["commandDigest"]
    );
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn direct_pool_qualification_and_stop_are_delivered_after_a_command_cursor() {
    let (mut f, request, assignment, _matrix) = Box::pin(prepared_pool(false)).await;
    f.policy = f.policy.with_agent_runtime_provisioning(true);
    let d = f
        .domain
        .poll_managed_runtime(&f.owner.p, &f.policy, ExecutorPollInput::default())
        .await
        .unwrap()
        .expect("direct pool can qualify without a Project");
    assert_eq!(d.command.original().assignment_id, assignment.id);
    super::submit_runtime(&f, &d, super::result(&d, "qualified", 200))
        .await
        .unwrap();
    let current = f
        .domain
        .pool_agent_request(&f.outsider.p, &request.id)
        .await
        .unwrap();
    f.domain
        .stop_pool_agent(
            &f.outsider.p,
            &request.id,
            crate::management_types::RevokeInput {
                command_id: "stop_pool_qualification".into(),
                expected_revision: current.revision,
            },
        )
        .await
        .unwrap();
    let stop = f
        .domain
        .poll_managed_runtime(
            &f.owner.p,
            &f.policy,
            ExecutorPollInput {
                after: Some(d.command.id().into()),
            },
        )
        .await
        .unwrap()
        .expect("command cursor must not hide assignment stop");
    assert!(matches!(
        stop.command,
        crate::management_agent_runtime_types::ManagedRuntimeCommand::Stop(_)
    ));
    assert_eq!(stop.command.original().assignment_id, assignment.id);
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn shared_device_login_releases_only_slot_and_rechecks_after_revocation() {
    use crate::Error;
    let (mut f, _, assignment, _) = Box::pin(prepared_pool(true)).await;
    let pool = f.domain.use_single_slot_pool(&f.url);
    let server = crate::transport::LoginServer::new().await;
    let input = || serde_json::from_value(json!({"assignmentId":assignment.id})).unwrap();
    let mut login = Box::pin(
        f.domain
            .shared_crypto_device(&f.owner.p, input(), &server.matrix),
    );
    tokio::select! {
        _ = server.wait_login() => (),
        result = &mut login => panic!("login did not reach Matrix: {result:?}"),
    }
    assert_eq!(pool.status().available, 1);
    assert!(matches!(
        f.domain
            .shared_crypto_device(&f.owner.p, input(), &server.matrix)
            .await,
        Err(Error::Conflict("matrix_device_issuance_pending"))
    ));
    let mut other = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("UPDATE hagency_agent_v1.devices SET revoked=true WHERE id=$1")
        .bind::<Text, _>(f.owner.p.device_id.as_deref().unwrap())
        .execute(&mut other)
        .await
        .unwrap();
    server.resume.notify_one();
    assert!(matches!(login.await, Err(Error::Unauthorized(_))));
    #[derive(QueryableByName)]
    struct Retired {
        #[diesel(sql_type=Bool)]
        matched: bool,
    }
    let retired = sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.executor_matrix_devices WHERE scope_id=$1 AND kind='shared' AND revoked AND retiring AND issuance_nonce IS NULL) AS matched")
        .bind::<Text,_>(&assignment.id).get_result::<Retired>(&mut other).await.unwrap();
    assert!(retired.matched);
}
