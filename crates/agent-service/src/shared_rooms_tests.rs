use diesel::OptionalExtension;

use super::*;
use crate::Error;

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn pool_agent_additional_project_room_is_owner_bound_and_keeps_original_chat() {
    let (f, request, assignment, matrix) = prepared_pool(true).await;
    let space = "!agent-space:example.test";
    let room = "!team-room:example.test";
    let owner = &f.outsider.p;
    let puppet = f
        .domain
        .managed_agent_matrix(owner, &f.policy, &request.id)
        .await
        .unwrap()
        .unwrap()
        .puppet_mxid;
    {
        let mut states = matrix.states.lock().unwrap();
        states.insert(space.into(),vec![
        json!({"type":"m.room.create","state_key":"","content":{"type":"m.space"}}),
        json!({"type":"m.room.member","state_key":owner.mxid,"content":{"membership":"join"}}),
        json!({"type":"m.room.power_levels","state_key":"","content":{"users":{owner.mxid.clone():100}}}),
        json!({"type":"m.space.child","state_key":room,"content":{"via":["example.test"]}}),
    ]);
        let mut events = states[&request.room_id].clone();
        events.retain(|e| e["state_key"] != puppet);
        events.push(json!({"type":"m.room.power_levels","state_key":"","content":{"users":{owner.mxid.clone():100,SERVICE:100}}}));
        events.push(json!({"type":"m.room.member","state_key":"@member:example.test","content":{"membership":"join"}}));
        states.insert(room.into(), events);
    }
    let sf = matrix
        .gateway
        .admin(space, &owner.mxid, None)
        .await
        .unwrap();
    let project = f
        .domain
        .register_project(owner, space, &sf, crate::api::now_ms())
        .await
        .unwrap();
    let rf = matrix
        .gateway
        .admin(room, &owner.mxid, Some(space))
        .await
        .unwrap();
    f.domain
        .register_room(owner, &project.id, room, &sf, &rf, crate::api::now_ms())
        .await
        .unwrap();
    let input = crate::domain::BindRoom {
        project_id: project.id.clone(),
        room_id: room.into(),
        idempotency_key: "add-team".into(),
    };
    assert!(
        f.domain
            .try_bind_shared_room(
                &f.owner.p,
                &assignment.agent_id,
                &input,
                &matrix.gateway,
                &matrix.matrix
            )
            .await
            .is_err(),
        "resource owner cannot bind someone else's Agent"
    );
    let added = f
        .domain
        .try_bind_shared_room(
            owner,
            &assignment.agent_id,
            &input,
            &matrix.gateway,
            &matrix.matrix,
        )
        .await
        .unwrap()
        .unwrap();
    for _ in 0..3 {
        f.domain
            .reconcile_shared_room(&added.binding.id, &matrix.gateway, &matrix.matrix)
            .await
            .unwrap();
    }
    let replay = f
        .domain
        .try_bind_shared_room(
            owner,
            &assignment.agent_id,
            &input,
            &matrix.gateway,
            &matrix.matrix,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(replay.binding.id, added.binding.id);
    assert_eq!(replay.binding.state, "active");
    assert!(
        f.domain
            .room_agents(owner, crate::api::now_ms())
            .await
            .unwrap()
            .iter()
            .any(|a| a.id == assignment.agent_id)
    );
    assert_eq!(
        f.domain
            .pool_agent_request(owner, &request.id)
            .await
            .unwrap()
            .room_id,
        request.room_id
    );
    // A local Agent may bind to the same registered room without replacing the pooled one.
    let facts = matrix
        .gateway
        .room(room, space, &owner.mxid, None)
        .await
        .unwrap();
    let local = f
        .domain
        .create_bound_agent(
            owner,
            crate::domain::CreateBoundAgent {
                project_id: project.id,
                room_id: room.into(),
                display_name: "Local teammate".into(),
                idempotency_key: "local-teammate".into(),
            },
            &facts,
            crate::api::now_ms(),
        )
        .await
        .unwrap();
    member(
        &mut matrix.states.lock().unwrap(),
        room,
        &local.agent.puppet_mxid,
        "join",
    );
    let facts = matrix
        .gateway
        .room(room, space, &owner.mxid, Some(&local.agent.puppet_mxid))
        .await
        .unwrap();
    f.domain
        .activate_binding(
            owner,
            &local.binding.id,
            local.binding.generation,
            &facts,
            crate::api::now_ms(),
        )
        .await
        .unwrap();
    let roster = f
        .domain
        .room_roster(owner, &input.project_id, room, crate::api::now_ms())
        .await
        .unwrap();
    assert!(roster.iter().any(|a| a.agent_id == assignment.agent_id));
    assert!(roster.iter().any(|a| a.agent_id == local.agent.id));
    let runtime = shared_poll(&f).await;
    let activity = save(&f, &runtime, "qualified", 101)
        .await
        .unwrap()
        .activity
        .unwrap();
    let mut event = crate::transport::RoutedEvent {
        event_id: "$no-mention".into(),
        room_id: room.into(),
        sender_mxid: owner.mxid.clone(),
        body: "Hello".into(),
        mentioned_mxids: Default::default(),
        thread_root: None,
        encrypted: false,
        is_edit: false,
    };
    f.domain
        .route_shared_event(&f.policy, &event, crate::api::now_ms(), &matrix.gateway)
        .await
        .unwrap();
    assert!(
        f.domain
            .poll_shared_work(
                &f.owner.p,
                &f.policy,
                activity.authority.clone(),
                &matrix.gateway
            )
            .await
            .unwrap()
            .is_none()
    );
    event.event_id = "$group-mention".into();
    event.sender_mxid = "@member:example.test".into();
    event.mentioned_mxids.insert(puppet.clone());
    f.domain
        .route_shared_event(&f.policy, &event, crate::api::now_ms(), &matrix.gateway)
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
    assert_eq!(work.room_id, room);
    assert_eq!(work.room_binding.as_ref().unwrap().id, added.binding.id);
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
        .start_current_work(&f.owner.p, &f.policy, input.clone(), &matrix.gateway)
        .await
        .unwrap();
    matrix.states.lock().unwrap().get_mut(room).unwrap().push(json!({"type":"m.room.encryption","state_key":"","content":{"algorithm":"m.megolm.v1.aes-sha2"}}));
    let encrypted = crate::transport::RoutedEvent {
        event_id: "$extra-room-encrypted".into(),
        room_id: room.into(),
        sender_mxid: "@member:example.test".into(),
        body: String::new(),
        mentioned_mxids: Default::default(),
        thread_root: None,
        encrypted: true,
        is_edit: false,
    };
    f.domain
        .route_shared_event(&f.policy, &encrypted, crate::api::now_ms(), &matrix.gateway)
        .await
        .unwrap();
    let scopes = f.domain.shared_crypto_poll(&f.owner.p, None).await.unwrap();
    assert!(
        scopes["scopes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["roomId"] == room && s["events"].as_array().is_some_and(|e| !e.is_empty()))
    );
    let confirm = json!({"assignmentId":assignment.id,"eventId":encrypted.event_id,"addressed":true,"mentioned":true});
    f.domain
        .shared_crypto_confirm(
            &f.owner.p,
            serde_json::from_value(confirm).unwrap(),
            &matrix.gateway,
        )
        .await
        .unwrap();
    member(
        &mut matrix.states.lock().unwrap(),
        room,
        &owner.mxid,
        "leave",
    );
    f.domain
        .reconcile_shared_room(&added.binding.id, &matrix.gateway, &matrix.matrix)
        .await
        .unwrap();
    assert!(
        f.domain
            .start_current_work(&f.owner.p, &f.policy, input, &matrix.gateway)
            .await
            .is_err()
    );
    let history = f
        .domain
        .shared_intake_history(
            owner,
            &assignment.id,
            crate::management_shared_intake_types::SharedIntakeQuery { after: None },
        )
        .await
        .unwrap();
    assert!(
        history
            .items
            .iter()
            .any(|r| r.event_id == encrypted.event_id && r.state == "cancelled"),
        "revocation cancels queued messages from the former room generation"
    );
    assert_eq!(
        f.domain
            .managed_agent_matrix(owner, &f.policy, &request.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "matrix_verified",
        "leaving an extra room preserves the original conversation"
    );
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn pool_original_room_becomes_group_requires_mentions_even_from_owner() {
    let (f, request, assignment, matrix) = prepared_pool(true).await;
    member(
        &mut matrix.states.lock().unwrap(),
        &request.room_id,
        "@member:example.test",
        "join",
    );
    let puppet = f
        .domain
        .managed_agent_matrix(&f.outsider.p, &f.policy, &request.id)
        .await
        .unwrap()
        .unwrap()
        .puppet_mxid;
    for (i, sender) in [&f.outsider.p.mxid, "@member:example.test"]
        .into_iter()
        .enumerate()
    {
        let mut event = crate::transport::RoutedEvent {
            event_id: format!("$plain{i}"),
            room_id: request.room_id.clone(),
            sender_mxid: sender.to_owned(),
            body: "Hello".into(),
            mentioned_mxids: Default::default(),
            thread_root: Some("$old-thread".into()),
            encrypted: false,
            is_edit: false,
        };
        f.domain
            .route_shared_event(&f.policy, &event, crate::api::now_ms(), &matrix.gateway)
            .await
            .unwrap();
        event.event_id = format!("$mentioned{i}");
        event.mentioned_mxids.insert(puppet.clone());
        f.domain
            .route_shared_event(&f.policy, &event, crate::api::now_ms(), &matrix.gateway)
            .await
            .unwrap();
    }
    let history = f
        .domain
        .shared_intake_history(
            &f.outsider.p,
            &assignment.id,
            crate::management_shared_intake_types::SharedIntakeQuery { after: None },
        )
        .await
        .unwrap();
    assert_eq!(history.items.len(), 2);
    assert!(
        history
            .items
            .iter()
            .all(|r| r.event_id.starts_with("$mentioned") && r.state == "pending")
    );
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn encrypted_pool_group_needs_explicit_mention_including_owner_and_threads() {
    let (f, request, assignment, matrix) = prepared_pool(true).await;
    {
        let mut states = matrix.states.lock().unwrap();
        member(
            &mut states,
            &request.room_id,
            "@member:example.test",
            "join",
        );
        states.get_mut(&request.room_id).unwrap().push(json!({"type":"m.room.encryption","state_key":"","content":{"algorithm":"m.megolm.v1.aes-sha2"}}));
    }
    for (index, sender) in [&f.outsider.p.mxid, "@member:example.test"]
        .into_iter()
        .enumerate()
    {
        for mentioned in [false, true] {
            let event = crate::transport::RoutedEvent {
                event_id: format!("$encrypted-{index}-{mentioned}"),
                room_id: request.room_id.clone(),
                sender_mxid: sender.to_owned(),
                body: String::new(),
                mentioned_mxids: Default::default(),
                thread_root: None,
                encrypted: true,
                is_edit: false,
            };
            f.domain
                .route_shared_event(&f.policy, &event, crate::api::now_ms(), &matrix.gateway)
                .await
                .unwrap();
            let input = json!({"assignmentId":assignment.id,"eventId":event.event_id,"addressed":true,"mentioned":mentioned,"threadRoot":"$existing-thread"});
            let result = f
                .domain
                .shared_crypto_confirm(
                    &f.owner.p,
                    serde_json::from_value(input).unwrap(),
                    &matrix.gateway,
                )
                .await
                .unwrap();
            assert_eq!(
                result["confirmed"], mentioned,
                "decryption or an existing thread must not authorize unmentioned group messages"
            );
        }
    }
    let history = f
        .domain
        .shared_intake_history(
            &f.outsider.p,
            &assignment.id,
            crate::management_shared_intake_types::SharedIntakeQuery { after: None },
        )
        .await
        .unwrap();
    assert_eq!(history.items.len(), 2);
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn recovered_active_room_requires_fresh_membership_and_never_undoes_a_kick() {
    let (f, request, assignment, matrix) = prepared_pool(true).await;
    let owner = &f.outsider.p;
    let puppet = f
        .domain
        .managed_agent_matrix(owner, &f.policy, &request.id)
        .await
        .unwrap()
        .unwrap()
        .puppet_mxid;
    let space = "!recovered_space:example.test";
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    db.batch_execute("INSERT INTO hagency_agent_v1.projects(id,space_id,creation_policy) VALUES('recovered_project','!recovered_space:example.test','{}')").await.unwrap();
    for (name, requires_membership, present) in [
        ("unobserved_kick", true, false),
        ("still_member", true, true),
        ("expired_cleanup", false, false),
    ] {
        let room = format!("!{name}:example.test");
        {
            let mut states = matrix.states.lock().unwrap();
            let mut events = states[&request.room_id].clone();
            events.retain(|e| e["state_key"] != puppet);
            events.push(json!({"type":"m.room.power_levels","state_key":"","content":{"users":{owner.mxid.clone():100,SERVICE:100}}}));
            if present {
                events.push(json!({"type":"m.room.member","state_key":puppet,"content":{"membership":"join"}}));
            }
            states.insert(room.clone(), events);
            states.entry(space.into()).or_insert_with(||vec![json!({"type":"m.room.create","state_key":"","content":{"type":"m.space"}}),json!({"type":"m.room.member","state_key":owner.mxid,"content":{"membership":"join"}})]).push(json!({"type":"m.space.child","state_key":room,"content":{"via":["example.test"]}}));
        }
        sql_query("INSERT INTO hagency_agent_v1.rooms(room_id,project_id,creation_policy) VALUES($1,'recovered_project','{}')").bind::<Text,_>(&room).execute(&mut db).await.unwrap();
        sql_query("INSERT INTO hagency_agent_v1.shared_agent_rooms(id,assignment_id,agent_id,project_id,room_id,state,restoration_requires_membership) VALUES($1,$2,$3,'recovered_project',$4,'joining',$5)").bind::<Text,_>(name).bind::<Text,_>(&assignment.id).bind::<Text,_>(&assignment.agent_id).bind::<Text,_>(&room).bind::<Bool,_>(requires_membership).execute(&mut db).await.unwrap();
        let calls = matrix.calls.lock().unwrap().len();
        f.domain
            .reconcile_shared_room(name, &matrix.gateway, &matrix.matrix)
            .await
            .unwrap();
        #[derive(QueryableByName)]
        struct RoomState {
            #[diesel(sql_type=Text)]
            state: String,
            #[diesel(sql_type=diesel::sql_types::Nullable<Text>)]
            departure_reason: Option<String>,
        }
        let result = sql_query(
            "SELECT state,departure_reason FROM hagency_agent_v1.shared_agent_rooms WHERE id=$1",
        )
        .bind::<Text, _>(name)
        .get_result::<RoomState>(&mut db)
        .await
        .unwrap();
        match name {
            "unobserved_kick" => {
                assert_eq!(result.state, "left");
                assert_eq!(
                    result.departure_reason.as_deref(),
                    Some("membership_removed")
                );
                assert_eq!(
                    matrix.calls.lock().unwrap().len(),
                    calls,
                    "recovery must not reinvite a removed Agent"
                );
            }
            "still_member" => {
                assert_eq!(result.state, "active");
                assert_eq!(matrix.calls.lock().unwrap().len(), calls);
            }
            _ => {
                assert_eq!(result.state, "joining");
                assert_eq!(
                    matrix.calls.lock().unwrap().len(),
                    calls + 1,
                    "proven expiry cleanup can invite again"
                );
            }
        }
    }
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn encrypted_ingress_uses_its_source_clock_without_rewriting_received_time() {
    let (f, request, assignment, matrix) = prepared_pool(true).await;
    matrix.states.lock().unwrap().get_mut(&request.room_id).unwrap().push(json!({"type":"m.room.encryption","state_key":"","content":{"algorithm":"m.megolm.v1.aes-sha2"}}));
    let received = now_ms();
    let event = crate::transport::RoutedEvent {
        event_id: "$clock-skew-ciphertext".into(),
        room_id: request.room_id.clone(),
        sender_mxid: f.outsider.p.mxid.clone(),
        body: String::new(),
        mentioned_mxids: Default::default(),
        thread_root: None,
        encrypted: true,
        is_edit: false,
    };
    // Reproduce the measured Docker PostgreSQL clock lag deterministically.
    f.domain
        .set_management_test_clock(received - 1)
        .await
        .unwrap();
    f.domain
        .route_shared_event(&f.policy, &event, received, &matrix.gateway)
        .await
        .unwrap();
    f.domain.reset_management_test_clock().await.unwrap();
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    #[derive(QueryableByName)]
    struct Received {
        #[diesel(sql_type=BigInt)]
        received_at_ms: i64,
    }
    let saved=sql_query("SELECT received_at_ms FROM hagency_agent_v1.management_shared_e2ee_candidates WHERE assignment_id=$1 AND event_id=$2").bind::<Text,_>(&assignment.id).bind::<Text,_>(&event.event_id).get_result::<Received>(&mut db).await.unwrap();
    assert_eq!(
        saved.received_at_ms, received,
        "never restamp old messages across a control or quota boundary"
    );
    let input = json!({"assignmentId":assignment.id,"eventId":event.event_id,"addressed":true,"mentioned":false});
    assert_eq!(
        f.domain
            .shared_crypto_confirm(
                &f.owner.p,
                serde_json::from_value(input).unwrap(),
                &matrix.gateway
            )
            .await
            .unwrap()["confirmed"],
        true
    );
    let future = crate::transport::RoutedEvent {
        event_id: "$future-ciphertext".into(),
        ..event
    };
    let future_received = now_ms() + 2000;
    assert!(matches!(
        f.domain
            .route_shared_event(&f.policy, &future, future_received, &matrix.gateway)
            .await,
        Err(Error::Unavailable("shared_intake_clock_changed"))
    ));
    assert!(sql_query("SELECT received_at_ms FROM hagency_agent_v1.management_shared_e2ee_candidates WHERE assignment_id=$1 AND event_id=$2").bind::<Text,_>(&assignment.id).bind::<Text,_>(&future.event_id).get_result::<Received>(&mut db).await.optional().unwrap().is_none(),"future ingress stays retryable without inserting or restamping it");
    tokio::time::sleep(std::time::Duration::from_millis(
        (future_received - now_ms()).max(0) as u64 + 1,
    ))
    .await;
    f.domain
        .route_shared_event(&f.policy, &future, future_received, &matrix.gateway)
        .await
        .unwrap();
    let retried=sql_query("SELECT received_at_ms FROM hagency_agent_v1.management_shared_e2ee_candidates WHERE assignment_id=$1 AND event_id=$2").bind::<Text,_>(&assignment.id).bind::<Text,_>(&future.event_id).get_result::<Received>(&mut db).await.unwrap();
    assert_eq!(
        retried.received_at_ms, future_received,
        "same source receipt is admitted when the host catches up"
    );
}

/// A database from before the audience rule gains the audience column while
/// pool Agents exist. The upgrade must pass their row guards, leave them on
/// the room roster and in the owner's room picker, and keep them bindable.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn audience_upgrade_keeps_pool_agents_listed_and_bindable() {
    let (f, request, assignment, matrix) = prepared_pool(true).await;
    let space = "!upgrade-space:example.test";
    let room = "!upgrade-room:example.test";
    let owner = &f.outsider.p;
    let puppet = f
        .domain
        .managed_agent_matrix(owner, &f.policy, &request.id)
        .await
        .unwrap()
        .unwrap()
        .puppet_mxid;
    {
        let mut states = matrix.states.lock().unwrap();
        states.insert(space.into(),vec![
            json!({"type":"m.room.create","state_key":"","content":{"type":"m.space"}}),
            json!({"type":"m.room.member","state_key":owner.mxid,"content":{"membership":"join"}}),
            json!({"type":"m.room.power_levels","state_key":"","content":{"users":{owner.mxid.clone():100}}}),
            json!({"type":"m.space.child","state_key":room,"content":{"via":["example.test"]}}),
        ]);
        let mut events = states[&request.room_id].clone();
        events.retain(|e| e["state_key"] != puppet);
        events.push(json!({"type":"m.room.power_levels","state_key":"","content":{"users":{owner.mxid.clone():100,SERVICE:100}}}));
        events.push(json!({"type":"m.room.encryption","state_key":"","content":{"algorithm":"m.megolm.v1.aes-sha2"}}));
        states.insert(room.into(), events);
    }
    let now = crate::api::now_ms;
    let sf = matrix
        .gateway
        .admin(space, &owner.mxid, None)
        .await
        .unwrap();
    let project = f
        .domain
        .register_project(owner, space, &sf, now())
        .await
        .unwrap();
    let rf = matrix
        .gateway
        .admin(room, &owner.mxid, Some(space))
        .await
        .unwrap();
    f.domain
        .register_room(owner, &project.id, room, &sf, &rf, now())
        .await
        .unwrap();
    // One personal Agent already serves the project room, one never left its owner.
    let facts = matrix
        .gateway
        .room(room, space, &owner.mxid, None)
        .await
        .unwrap();
    let serving = f
        .domain
        .create_bound_agent(
            owner,
            crate::domain::CreateBoundAgent {
                project_id: project.id.clone(),
                room_id: room.into(),
                display_name: "Serving teammate".into(),
                idempotency_key: "serving-teammate".into(),
            },
            &facts,
            now(),
        )
        .await
        .unwrap();
    member(
        &mut matrix.states.lock().unwrap(),
        room,
        &serving.agent.puppet_mxid,
        "join",
    );
    let facts = matrix
        .gateway
        .room(room, space, &owner.mxid, Some(&serving.agent.puppet_mxid))
        .await
        .unwrap();
    f.domain
        .activate_binding(
            owner,
            &serving.binding.id,
            serving.binding.generation,
            &facts,
            now(),
        )
        .await
        .unwrap();
    let kept = f
        .domain
        .create_agent(
            owner,
            crate::domain::CreateAgent {
                visibility: Default::default(),
                display_name: "Kept at home".into(),
                idempotency_key: "kept-at-home".into(),
            },
            now(),
        )
        .await
        .unwrap();

    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    // Recreate the deployment from before audience support and Diesel adoption.
    db.batch_execute(
        "DROP TABLE public.__diesel_schema_migrations;
        DROP TABLE hagency_agent_v1.agent_crypto_identities;
        ALTER TABLE hagency_agent_v1.agents DROP COLUMN visibility",
    )
    .await
    .unwrap();
    let upgraded = DomainStore::open(&f.url, "example.test", "_hagency_test_")
        .await
        .unwrap();
    #[derive(QueryableByName)]
    struct Audience {
        #[diesel(sql_type=Text)]
        visibility: String,
    }
    for (id, expected) in [
        (&assignment.agent_id, "private"),
        (&serving.agent.id, "public"),
        (&kept.id, "private"),
    ] {
        let stored = sql_query("SELECT visibility FROM hagency_agent_v1.agents WHERE id=$1")
            .bind::<Text, _>(id)
            .get_result::<Audience>(&mut db)
            .await
            .unwrap();
        assert_eq!(stored.visibility, expected);
    }

    let input = crate::domain::BindRoom {
        project_id: project.id.clone(),
        room_id: room.into(),
        idempotency_key: "upgrade-team".into(),
    };
    let added = upgraded
        .try_bind_shared_room(
            owner,
            &assignment.agent_id,
            &input,
            &matrix.gateway,
            &matrix.matrix,
        )
        .await
        .unwrap()
        .expect("a pool Agent binds in an encrypted project room without an audience setting");
    for _ in 0..3 {
        upgraded
            .reconcile_shared_room(&added.binding.id, &matrix.gateway, &matrix.matrix)
            .await
            .unwrap();
    }
    let roster = upgraded
        .room_roster(owner, &project.id, room, now())
        .await
        .unwrap();
    assert!(
        roster
            .iter()
            .any(|a| a.agent_id == assignment.agent_id && a.visibility == "public")
    );
    let picker = upgraded.room_agents(owner, now()).await.unwrap();
    assert!(
        picker.iter().any(|a| a.id == assignment.agent_id
            && a.visibility == crate::domain::AgentVisibility::Public)
    );
    assert!(
        picker
            .iter()
            .any(|a| a.id == kept.id && a.visibility == crate::domain::AgentVisibility::Private)
    );
    // The server-wide directory lists published personal Agents only.
    let directory = upgraded.discover_agents(owner, now()).await.unwrap();
    assert!(directory.iter().any(|a| a.id == serving.agent.id));
    assert!(
        !directory
            .iter()
            .any(|a| a.id == assignment.agent_id || a.id == kept.id)
    );
    // The personal listing and the audience setting never reach a pool Agent.
    assert!(
        !upgraded
            .agents(owner, now())
            .await
            .unwrap()
            .iter()
            .any(|a| a.id == assignment.agent_id)
    );
    assert!(
        upgraded
            .set_visibility(
                owner,
                &assignment.agent_id,
                crate::domain::AgentVisibility::Public,
                now()
            )
            .await
            .is_err()
    );
}

/// A pooled Agent holds no binding. The computer that runs its live assignment
/// finds the space's project folder in the Rooms added for the Agent and in its
/// original Room once that Room belongs to the space; the Agent's manager does
/// not run it there and gets nothing.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn pool_agent_room_project_folder_reaches_its_executor_only() {
    let (f, request, assignment, matrix) = prepared_pool(true).await;
    let space = "!folder-space:example.test";
    let room = "!folder-room:example.test";
    let manager = &f.outsider.p;
    let puppet = f
        .domain
        .managed_agent_matrix(manager, &f.policy, &request.id)
        .await
        .unwrap()
        .unwrap()
        .puppet_mxid;
    let admin_levels = json!({"type":"m.room.power_levels","state_key":"","content":{"users":{manager.mxid.clone():100,SERVICE:100}}});
    {
        let mut states = matrix.states.lock().unwrap();
        states.insert(space.into(),vec![
            json!({"type":"m.room.create","state_key":"","content":{"type":"m.space"}}),
            json!({"type":"m.room.member","state_key":manager.mxid,"content":{"membership":"join"}}),
            json!({"type":"m.room.power_levels","state_key":"","content":{"users":{manager.mxid.clone():100}}}),
            json!({"type":"m.space.child","state_key":room,"content":{"via":["example.test"]}}),
            json!({"type":"m.space.child","state_key":request.room_id,"content":{"via":["example.test"]}}),
        ]);
        let mut events = states[&request.room_id].clone();
        events.retain(|e| e["state_key"] != puppet);
        events.push(admin_levels.clone());
        states.insert(room.into(), events);
    }
    let now = crate::api::now_ms;
    let sf = matrix
        .gateway
        .admin(space, &manager.mxid, None)
        .await
        .unwrap();
    let (project, folder) = f
        .domain
        .adopt_project(manager, space, Some("Pool work"), &sf, now())
        .await
        .unwrap();
    assert_eq!(folder.as_deref(), Some("Pool work"));
    let rf = matrix
        .gateway
        .admin(room, &manager.mxid, Some(space))
        .await
        .unwrap();
    f.domain
        .register_room(manager, &project.id, room, &sf, &rf, now())
        .await
        .unwrap();
    let service = svc(&f, matrix.gateway.clone());
    let ask = async |token: &str, room: &str| {
        let mut response = TestClient::get(format!(
            "https://example.test/hagency/api/v1/room-project-folder?roomId={}",
            percent_encoding::utf8_percent_encode(room, percent_encoding::NON_ALPHANUMERIC)
        ))
        .add_header("host", "example.test", true)
        .bearer_auth(token)
        .send(&service)
        .await;
        assert_eq!(response.status_code, Some(StatusCode::OK), "{room}");
        response.take_json::<Value>().await.unwrap()
    };
    let shown = json!({"projectFolder":{"projectId":project.id,"folder":"Pool work"}});
    let hidden = json!({"projectFolder":null});
    assert_eq!(
        ask(&f.owner.token, room).await,
        hidden,
        "no Agent there yet"
    );

    let input = crate::domain::BindRoom {
        project_id: project.id.clone(),
        room_id: room.into(),
        idempotency_key: "folder-room".into(),
    };
    let added = f
        .domain
        .try_bind_shared_room(
            manager,
            &assignment.agent_id,
            &input,
            &matrix.gateway,
            &matrix.matrix,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(added.binding.state, "joining");
    // The executor device bearer of the live assignment, and its owner's
    // session, see the folder while the Agent joins and once it is active.
    for token in [&f.owner.token, &f.owner.session] {
        assert_eq!(ask(token, room).await, shown);
    }
    for _ in 0..3 {
        f.domain
            .reconcile_shared_room(&added.binding.id, &matrix.gateway, &matrix.matrix)
            .await
            .unwrap();
    }
    #[derive(QueryableByName)]
    struct RoomState {
        #[diesel(sql_type=Text)]
        state: String,
    }
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    let state = async |db: &mut AsyncPgConnection| {
        sql_query("SELECT state FROM hagency_agent_v1.shared_agent_rooms WHERE id=$1")
            .bind::<Text, _>(&added.binding.id)
            .get_result::<RoomState>(db)
            .await
            .unwrap()
            .state
    };
    assert_eq!(state(&mut db).await, "active");
    assert_eq!(ask(&f.owner.token, room).await, shown);
    // The manager does not run the Agent; neither does anyone else.
    for token in [&f.outsider.token, &f.outsider.session, &f.admin.token] {
        assert_eq!(ask(token, room).await, hidden);
    }

    // The original Room counts once it is a Room of the space.
    assert_eq!(ask(&f.owner.token, &request.room_id).await, hidden);
    matrix
        .states
        .lock()
        .unwrap()
        .get_mut(&request.room_id)
        .unwrap()
        .push(admin_levels);
    let of = matrix
        .gateway
        .admin(&request.room_id, &manager.mxid, Some(space))
        .await
        .unwrap();
    f.domain
        .register_room(manager, &project.id, &request.room_id, &sf, &of, now())
        .await
        .unwrap();
    assert_eq!(ask(&f.owner.token, &request.room_id).await, shown);
    assert_eq!(ask(&f.outsider.token, &request.room_id).await, hidden);

    // An added Room the Agent leaves stops counting; the original one stays.
    member(
        &mut matrix.states.lock().unwrap(),
        room,
        &manager.mxid,
        "leave",
    );
    f.domain
        .reconcile_shared_room(&added.binding.id, &matrix.gateway, &matrix.matrix)
        .await
        .unwrap();
    assert!(matches!(state(&mut db).await.as_str(), "leaving" | "left"));
    assert_eq!(ask(&f.owner.token, room).await, hidden);
    assert_eq!(ask(&f.owner.token, &request.room_id).await, shown);
}

/// Run alone: this deliberately holds the global authorization lock for 31s,
/// so running other authority tests against the same database would age their facts.
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database; run alone, holds authorization lock for 31s"]
async fn shared_room_reconcile_rejects_observation_aged_by_a_database_lock_wait() {
    let (f, request, assignment, matrix) = prepared_pool(true).await;
    let space = "!agent-space:example.test";
    let room = "!team-room:example.test";
    let owner = &f.outsider.p;
    let puppet = f
        .domain
        .managed_agent_matrix(owner, &f.policy, &request.id)
        .await
        .unwrap()
        .unwrap()
        .puppet_mxid;
    {
        let mut states = matrix.states.lock().unwrap();
        states.insert(space.into(),vec![
        json!({"type":"m.room.create","state_key":"","content":{"type":"m.space"}}),
        json!({"type":"m.room.member","state_key":owner.mxid,"content":{"membership":"join"}}),
        json!({"type":"m.room.power_levels","state_key":"","content":{"users":{owner.mxid.clone():100}}}),
        json!({"type":"m.space.child","state_key":room,"content":{"via":["example.test"]}}),
    ]);
        let mut events = states[&request.room_id].clone();
        events.retain(|e| e["state_key"] != puppet);
        events.push(json!({"type":"m.room.power_levels","state_key":"","content":{"users":{owner.mxid.clone():100,SERVICE:100}}}));
        events.push(json!({"type":"m.room.member","state_key":"@member:example.test","content":{"membership":"join"}}));
        states.insert(room.into(), events);
    }
    let sf = matrix
        .gateway
        .admin(space, &owner.mxid, None)
        .await
        .unwrap();
    let project = f
        .domain
        .register_project(owner, space, &sf, crate::api::now_ms())
        .await
        .unwrap();
    let rf = matrix
        .gateway
        .admin(room, &owner.mxid, Some(space))
        .await
        .unwrap();
    f.domain
        .register_room(owner, &project.id, room, &sf, &rf, crate::api::now_ms())
        .await
        .unwrap();
    let input = crate::domain::BindRoom {
        project_id: project.id.clone(),
        room_id: room.into(),
        idempotency_key: "add-team".into(),
    };
    let added = f
        .domain
        .try_bind_shared_room(
            owner,
            &assignment.agent_id,
            &input,
            &matrix.gateway,
            &matrix.matrix,
        )
        .await
        .unwrap()
        .unwrap();
    let old = added.binding;
    let read_done = Arc::new(tokio::sync::Notify::new());
    let states = matrix.states.clone();
    let seen = read_done.clone();
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let gateway = Gateway::new(
        Arc::new(move |room| {
            let states = states.clone();
            let seen = seen.clone();
            let reads = reads.clone();
            Box::pin(async move {
                let state = states.lock().unwrap().get(&room).cloned().unwrap();
                // The third read is the invite check, after room facts were stamped.
                // Bring those facts near expiry before the bounded writer wait begins.
                if reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 2 {
                    tokio::time::sleep(std::time::Duration::from_millis(28_000)).await;
                    seen.notify_one();
                }
                Ok(state)
            })
        }),
        SERVICE.into(),
    );
    let mut blocker = AsyncPgConnection::establish(&f.url).await.unwrap();
    blocker
        .batch_execute("SELECT pg_advisory_lock(5210750088328904)")
        .await
        .unwrap();
    let domain = f.domain.clone();
    let binding = old.id.clone();
    let client = matrix.matrix.clone();
    let task = tokio::spawn(async move {
        domain
            .reconcile_shared_room(&binding, &gateway, &client)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(35), read_done.notified())
        .await
        .expect("facts read before waiting on DB authorization");
    let calls = matrix.calls.lock().unwrap().len();
    tokio::time::sleep(std::time::Duration::from_millis(2_200)).await;
    blocker
        .batch_execute("SELECT pg_advisory_unlock(5210750088328904)")
        .await
        .unwrap();
    assert!(matches!(
        task.await.unwrap(),
        Err(Error::Unavailable("matrix_state_unavailable"))
    ));
    assert_eq!(
        matrix.calls.lock().unwrap().len(),
        calls,
        "stale observations cannot authorize a Matrix mutation"
    );
    #[derive(QueryableByName)]
    struct Saved {
        #[diesel(sql_type=Text)]
        state: String,
        #[diesel(sql_type=BigInt)]
        generation: i64,
    }
    let saved =
        sql_query("SELECT state,generation FROM hagency_agent_v1.shared_agent_rooms WHERE id=$1")
            .bind::<Text, _>(&old.id)
            .get_result::<Saved>(&mut blocker)
            .await
            .unwrap();
    assert_eq!(
        (saved.state, saved.generation),
        (old.state, old.generation),
        "stale facts cannot advance the binding state either"
    );
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn pool_agent_room_binding_is_listed_survives_service_pause_and_can_be_left() {
    let (f, request, assignment, matrix) = prepared_pool(true).await;
    let space = "!agent-space:example.test";
    let room = "!team-room:example.test";
    let owner = &f.outsider.p;
    let puppet = f
        .domain
        .managed_agent_matrix(owner, &f.policy, &request.id)
        .await
        .unwrap()
        .unwrap()
        .puppet_mxid;
    {
        let mut states = matrix.states.lock().unwrap();
        states.insert(space.into(),vec![
        json!({"type":"m.room.create","state_key":"","content":{"type":"m.space"}}),
        json!({"type":"m.room.member","state_key":owner.mxid,"content":{"membership":"join"}}),
        json!({"type":"m.room.power_levels","state_key":"","content":{"users":{owner.mxid.clone():100}}}),
        json!({"type":"m.space.child","state_key":room,"content":{"via":["example.test"]}}),
    ]);
        let mut events = states[&request.room_id].clone();
        events.retain(|e| e["state_key"] != puppet);
        events.push(json!({"type":"m.room.power_levels","state_key":"","content":{"users":{owner.mxid.clone():100,SERVICE:100}}}));
        states.insert(room.into(), events);
    }
    let sf = matrix
        .gateway
        .admin(space, &owner.mxid, None)
        .await
        .unwrap();
    let project = f
        .domain
        .register_project(owner, space, &sf, crate::api::now_ms())
        .await
        .unwrap();
    let rf = matrix
        .gateway
        .admin(room, &owner.mxid, Some(space))
        .await
        .unwrap();
    f.domain
        .register_room(owner, &project.id, room, &sf, &rf, crate::api::now_ms())
        .await
        .unwrap();
    let input = crate::domain::BindRoom {
        project_id: project.id.clone(),
        room_id: room.into(),
        idempotency_key: "add-team".into(),
    };
    let added = f
        .domain
        .try_bind_shared_room(
            owner,
            &assignment.agent_id,
            &input,
            &matrix.gateway,
            &matrix.matrix,
        )
        .await
        .unwrap()
        .unwrap();
    for _ in 0..3 {
        f.domain
            .reconcile_shared_room(&added.binding.id, &matrix.gateway, &matrix.matrix)
            .await
            .unwrap();
    }
    let id = added.binding.id.clone();
    assert!(crate::domain::is_shared_room_binding(&id));

    // The owner can find and read the binding it created; nobody else can.
    let listed = f
        .domain
        .bindings(owner, &assignment.agent_id, crate::api::now_ms())
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(
        (listed[0].id.as_str(), listed[0].state.as_str()),
        (id.as_str(), "active")
    );
    let read = f
        .domain
        .binding(owner, &id, crate::api::now_ms())
        .await
        .unwrap();
    assert_eq!(
        (read.room_id.as_str(), read.generation),
        (room, added.binding.generation)
    );
    assert!(matches!(
        f.domain
            .binding(&f.owner.p, &id, crate::api::now_ms())
            .await,
        Err(Error::Unauthorized(_))
    ));
    assert!(matches!(
        f.domain
            .bindings(&f.owner.p, &assignment.agent_id, crate::api::now_ms())
            .await,
        Err(Error::Unauthorized(_))
    ));
    assert!(matches!(
        f.domain
            .leave_shared_room(&f.owner.p, &id, crate::api::now_ms())
            .await,
        Err(Error::Unauthorized(_))
    ));

    #[derive(QueryableByName)]
    struct Served {
        #[diesel(sql_type=BigInt)]
        count: i64,
    }
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    let served = async |db: &mut AsyncPgConnection| {
        sql_query("SELECT count(*)::bigint AS count FROM hagency_agent_v1.shared_room_memberships WHERE binding_id=$1")
            .bind::<Text, _>(&id)
            .get_result::<Served>(db)
            .await
            .unwrap()
            .count
    };
    assert_eq!(served(&mut db).await, 1);

    // A temporary administrator pause stops serving but keeps the membership.
    let calls = matrix.calls.lock().unwrap().len();
    let facts = matrix
        .gateway
        .admin(room, &owner.mxid, Some(space))
        .await
        .unwrap();
    f.domain
        .suspend_room_bindings(owner, &project.id, room, &facts, crate::api::now_ms())
        .await
        .unwrap();
    for _ in 0..2 {
        f.domain
            .reconcile_shared_room(&id, &matrix.gateway, &matrix.matrix)
            .await
            .unwrap();
    }
    let paused = f
        .domain
        .binding(owner, &id, crate::api::now_ms())
        .await
        .unwrap();
    assert_eq!(
        (paused.state.as_str(), paused.generation),
        ("active", added.binding.generation),
        "a service pause is not a loss of room authority"
    );
    assert_eq!(
        matrix.calls.lock().unwrap().len(),
        calls,
        "no Matrix leave while paused"
    );
    assert_eq!(served(&mut db).await, 0, "paused rooms are not served");
    let facts = matrix
        .gateway
        .admin(room, &owner.mxid, Some(space))
        .await
        .unwrap();
    f.domain
        .clear_room_pause(owner, &project.id, room, &facts, crate::api::now_ms())
        .await
        .unwrap();
    assert_eq!(
        served(&mut db).await,
        1,
        "clearing the pause restores service"
    );

    // Owner leave is durable intent; the reconciler performs the departure.
    let leaving = f
        .domain
        .leave_shared_room(owner, &id, crate::api::now_ms())
        .await
        .unwrap();
    assert_eq!(leaving.state, "leaving");
    assert_eq!(leaving.generation, added.binding.generation + 1);
    assert_eq!(served(&mut db).await, 0);
    for _ in 0..2 {
        f.domain
            .reconcile_shared_room(&id, &matrix.gateway, &matrix.matrix)
            .await
            .unwrap();
    }
    assert!(
        matrix
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.ends_with("/leave"))
    );
    let left = f
        .domain
        .leave_shared_room(owner, &id, crate::api::now_ms())
        .await
        .unwrap();
    assert_eq!(
        (left.state.as_str(), left.generation),
        ("left", leaving.generation)
    );
    #[derive(QueryableByName)]
    struct Reason {
        #[diesel(sql_type=diesel::sql_types::Nullable<Text>)]
        departure_reason: Option<String>,
    }
    assert_eq!(
        sql_query("SELECT departure_reason FROM hagency_agent_v1.shared_agent_rooms WHERE id=$1")
            .bind::<Text, _>(&id)
            .get_result::<Reason>(&mut db)
            .await
            .unwrap()
            .departure_reason,
        None,
        "an owner departure is never restored by a later reallocation"
    );
    assert_eq!(
        f.domain
            .bindings(owner, &assignment.agent_id, crate::api::now_ms())
            .await
            .unwrap()[0]
            .state,
        "left"
    );
}
