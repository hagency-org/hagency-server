//! The pools of one provider account of an owner are offered from one
//! device: an offer that names the account (`accountKey`) is refused from
//! another device while a pool of that account is open on the first.
use super::*;

const ACCOUNT: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const OTHER_ACCOUNT: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

fn code<T: std::fmt::Debug>(r: crate::Result<T>) -> String {
    r.unwrap_err().to_string()
}
fn keyed(f: &Fixture, id: &str, account: Option<&str>) -> ContributionInput {
    ContributionInput {
        account_key: account.map(Into::into),
        ..offer(f, id)
    }
}
/// The owner's second device, which may offer pools as well.
async fn second_device(f: &Fixture) -> &Principal {
    f.domain
        .observe_shared_daemon_protocol(&f.coordinator.p, true)
        .await
        .unwrap();
    &f.coordinator.p
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn an_account_s_pools_are_offered_from_one_device() {
    let f = fixture().await;
    let laptop = &f.owner.p;
    let desktop = second_device(&f).await;
    f.domain
        .create_contribution(laptop, &f.policy, keyed(&f, "pool_one", Some(ACCOUNT)))
        .await
        .unwrap();
    // The same device may offer several pools of the account.
    f.domain
        .create_contribution(laptop, &f.policy, keyed(&f, "pool_two", Some(ACCOUNT)))
        .await
        .unwrap();
    assert_eq!(
        code(
            f.domain
                .create_contribution(desktop, &f.policy, keyed(&f, "pool_three", Some(ACCOUNT)))
                .await
        ),
        "contribution_account_on_another_device"
    );
    // Another account, or an offer that names none, is not held.
    f.domain
        .create_contribution(
            desktop,
            &f.policy,
            keyed(&f, "pool_four", Some(OTHER_ACCOUNT)),
        )
        .await
        .unwrap();
    f.domain
        .create_contribution(desktop, &f.policy, keyed(&f, "pool_five", None))
        .await
        .unwrap();
    // Another owner's pool of an account with the same key is not held.
    let other = fixture_at(f.url.clone()).await;
    other
        .domain
        .create_contribution(
            &other.owner.p,
            &other.policy,
            keyed(&other, "pool_one", Some(ACCOUNT)),
        )
        .await
        .unwrap();
    assert_eq!(
        code(
            f.domain
                .create_contribution(
                    laptop,
                    &f.policy,
                    keyed(&f, "pool_six", Some("not-a-digest"))
                )
                .await
        ),
        "invalid_resource_account"
    );
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_closed_pool_frees_its_account() {
    let f = fixture().await;
    let laptop = &f.owner.p;
    let desktop = second_device(&f).await;
    // Withdrawn by its owner.
    let first = f
        .domain
        .create_contribution(laptop, &f.policy, keyed(&f, "pool_one", Some(ACCOUNT)))
        .await
        .unwrap();
    f.domain
        .revoke_contribution(
            laptop,
            &f.policy,
            &first.contribution.id,
            RevokeInput {
                command_id: "withdraw_one".into(),
                expected_revision: first.contribution.revision,
            },
        )
        .await
        .unwrap();
    let second = f
        .domain
        .create_contribution(desktop, &f.policy, keyed(&f, "pool_two", Some(ACCOUNT)))
        .await
        .unwrap();
    assert_eq!(
        code(
            f.domain
                .create_contribution(laptop, &f.policy, keyed(&f, "pool_three", Some(ACCOUNT)))
                .await
        ),
        "contribution_account_on_another_device"
    );
    // Rejected by the administrator.
    f.domain
        .decide_management_request(
            &f.admin.p,
            &f.policy,
            &second.request.id,
            DecisionInput {
                command_id: "reject_two".into(),
                expected_revision: 1,
                decision: Decision::Reject,
            },
        )
        .await
        .unwrap();
    let third = f
        .domain
        .create_contribution(laptop, &f.policy, keyed(&f, "pool_four", Some(ACCOUNT)))
        .await
        .unwrap();
    // Its admission request expired with no decision.
    let mut db = AsyncPgConnection::establish(&f.url).await.unwrap();
    sql_query("UPDATE hagency_agent_v1.management_requests SET created_at_ms=$2,expires_at_ms=$3 WHERE id=$1")
        .bind::<Text, _>(&third.request.id)
        .bind::<BigInt, _>(now_ms() - 2000)
        .bind::<BigInt, _>(now_ms() - 1000)
        .execute(&mut db)
        .await
        .unwrap();
    f.domain
        .create_contribution(desktop, &f.policy, keyed(&f, "pool_five", Some(ACCOUNT)))
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database via HAGENCY_AGENT_TEST_DATABASE_URL"]
async fn a_command_sent_again_with_its_account_replays_its_receipt() {
    let f = fixture().await;
    let desktop = second_device(&f).await;
    // First sent before the Desktop named the account, then again with it.
    let first = f
        .domain
        .create_contribution(&f.owner.p, &f.policy, keyed(&f, "pool_one", None))
        .await
        .unwrap();
    let again = f
        .domain
        .create_contribution(&f.owner.p, &f.policy, keyed(&f, "pool_one", Some(ACCOUNT)))
        .await
        .unwrap();
    assert_eq!(again.contribution.id, first.contribution.id);
    // The pool it made names no account, so it holds none.
    f.domain
        .create_contribution(desktop, &f.policy, keyed(&f, "pool_two", Some(ACCOUNT)))
        .await
        .unwrap();
    // And the other way: sent with the account, then again without it.
    let keyed_first = f
        .domain
        .create_contribution(desktop, &f.policy, keyed(&f, "pool_three", Some(ACCOUNT)))
        .await
        .unwrap();
    let keyed_again = f
        .domain
        .create_contribution(desktop, &f.policy, keyed(&f, "pool_three", None))
        .await
        .unwrap();
    assert_eq!(keyed_again.contribution.id, keyed_first.contribution.id);
}
