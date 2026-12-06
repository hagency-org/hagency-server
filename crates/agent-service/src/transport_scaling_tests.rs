use super::*;
use diesel::sql_types::Json;

async fn database() -> (String, String, AsyncPgConnection) {
    let source = std::env::var("HAGENCY_AGENT_TEST_DATABASE_URL").unwrap();
    let mut admin = AsyncPgConnection::establish(&source).await.unwrap();
    let name = format!("hagency_scaling_{}", &secret_token()[..12]);
    admin
        .batch_execute(&format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    let mut url = url::Url::parse(&source).unwrap();
    url.set_path(&name);
    (name, url.into(), admin)
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn postgres_pending_routing_cursor_wraps_with_permanent_history_and_partial_indexes() {
    let (name, url, mut admin) = database().await;
    {
        let f = fixture_at(&url).await;
        let _inbox = crate::appservice::Inbox::open(&url, secret_token())
            .await
            .unwrap();
        let mut db = AsyncPgConnection::establish(&url).await.unwrap();
        db.batch_execute("INSERT INTO hagency_agent_v1.inbound_transactions SELECT 'history_'||i::text,'review','{\"events\":[]}'::jsonb,0 FROM generate_series(1,100000)i; INSERT INTO hagency_agent_v1.routing_jobs SELECT id,'routed',0 FROM hagency_agent_v1.inbound_transactions; INSERT INTO hagency_agent_v1.inbound_transactions VALUES ('pending_a','review','{\"events\":[]}',1),('pending_b','review','{\"events\":[]}',2),('pending_c','review','{\"events\":[]}',3); INSERT INTO hagency_agent_v1.routing_jobs SELECT id,'pending',received_at_ms FROM hagency_agent_v1.inbound_transactions WHERE id LIKE 'pending_%'; ANALYZE hagency_agent_v1.routing_jobs;").await.unwrap();
        for (cursor, expected) in [
            ("pending_b", vec!["pending_c", "pending_a"]),
            ("pending_c", vec!["pending_a", "pending_b"]),
            ("", vec!["pending_a", "pending_b"]),
        ] {
            let rows = f
                .transport
                .routing_candidates_after(cursor, 2)
                .await
                .unwrap();
            assert_eq!(
                rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
                expected
            );
        }
        #[derive(diesel::QueryableByName)]
        struct Plan {
            #[diesel(sql_type=Json, column_name="QUERY PLAN")]
            value: serde_json::Value,
        }
        let plan=sql_query("EXPLAIN (FORMAT JSON) SELECT count(*) FROM hagency_agent_v1.routing_jobs WHERE state='pending'").get_result::<Plan>(&mut db).await.unwrap().value;
        assert!(plan.to_string().contains("routing_jobs_pending_"), "{plan}");
        assert_eq!(
            sql_query(
                "SELECT count(*) AS total FROM hagency_agent_v1.routing_jobs WHERE state='routed'"
            )
            .get_result::<Count>(&mut db)
            .await
            .unwrap()
            .total,
            100000
        );
    }
    admin
        .batch_execute(&format!("DROP DATABASE {name}"))
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn postgres_shared_room_lookups_use_indexes() {
    let (name, url, mut admin) = database().await;
    {
        let _f = fixture_at(&url).await;
        let mut db = AsyncPgConnection::establish(&url).await.unwrap();
        // Bulk history only: bypass the history guards and foreign keys.
        db.batch_execute(
            "SET session_replication_role=replica;
            INSERT INTO hagency_agent_v1.management_shared_intake(id,assignment_id,event_id,event_payload,event_digest,control_revision,received_at_ms,expires_at_ms,state,reason)
             SELECT 'sin_'||i,'assignment_'||(i%50),'$event_'||i,jsonb_build_object('room_id','!room_'||(i%5000)||':example.test','sender_mxid','@user:example.test','body','hello')::text,'digest',1,i,i+1,'expired','event_expired'
             FROM generate_series(1,100000)i;
            INSERT INTO hagency_agent_v1.management_shared_e2ee_candidates(assignment_id,event_id,payload,received_at_ms,state)
             SELECT 'assignment_'||(i%50),'$event_'||i,jsonb_build_object('room_id','!room_'||(i%5000)||':example.test','sender_mxid','@user:example.test')::text,i,'confirmed'
             FROM generate_series(1,100000)i;
            SET session_replication_role=DEFAULT;
            ANALYZE hagency_agent_v1.management_shared_intake;
            ANALYZE hagency_agent_v1.management_shared_e2ee_candidates;",
        )
        .await
        .unwrap();
        #[derive(diesel::QueryableByName)]
        struct Plan {
            #[diesel(sql_type=Json, column_name="QUERY PLAN")]
            value: serde_json::Value,
        }
        for (query, index) in [
            (
                "SELECT i.id FROM hagency_agent_v1.management_shared_intake i WHERE i.event_payload::jsonb->>'room_id'='!room_7:example.test'",
                "shared_intake_room",
            ),
            (
                "SELECT c.assignment_id FROM hagency_agent_v1.management_shared_e2ee_candidates c WHERE c.payload::jsonb->>'room_id'='!room_7:example.test' AND c.received_at_ms>50000",
                "shared_e2ee_candidate_room",
            ),
        ] {
            let plan = sql_query(format!("EXPLAIN (FORMAT JSON) {query}"))
                .get_result::<Plan>(&mut db)
                .await
                .unwrap()
                .value;
            assert!(plan.to_string().contains(index), "{plan}");
            #[derive(diesel::QueryableByName)]
            struct Line {
                #[diesel(sql_type=diesel::sql_types::Text, column_name="QUERY PLAN")]
                value: String,
            }
            let text = sql_query(format!("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF) {query}"))
                .load::<Line>(&mut db)
                .await
                .unwrap();
            println!(
                "{index}:\n{}",
                text.into_iter()
                    .map(|l| l.value)
                    .collect::<Vec<_>>()
                    .join("\n")
            );
        }
    }
    admin
        .batch_execute(&format!("DROP DATABASE {name}"))
        .await
        .unwrap();
}
