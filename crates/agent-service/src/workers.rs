use std::collections::BTreeSet;

use serde_json::{Value, json};

use crate::api::now_ms;
use crate::appservice::Inbox;
use crate::gateway::Gateway;
use crate::matrix_client::MatrixClient;
use crate::transport::{RoutedEvent, TransportStore};
use crate::worker_runtime::{QueueContext, WorkerRuntime};
use crate::{Error, Result};

/// The durable context root fixes reply shape for the lifetime of the intent.
/// Only newly routed top-level owner DMs store their exact Room ID here; old
/// event-root intents retain their original thread content and transaction ID.
pub(crate) fn reply_content(owner_direct: bool, room: &str, root: &str, body: &str) -> Value {
    let mut content = json!({"msgtype":"m.text","body":body});
    if !owner_direct || root != room {
        content["m.relates_to"] = json!({"rel_type":"m.thread","event_id":root,
            "is_falling_back":true,"m.in_reply_to":{"event_id":root}});
    }
    crate::reply_format::add_markdown(&mut content);
    content
}

fn pause_notice_content(owner_direct: bool, room: &str, root: &str) -> Value {
    let mut content = reply_content(
        owner_direct,
        room,
        root,
        crate::transport::pause_notices::BODY,
    );
    // Matrix bots conventionally ignore notices, preventing automated reply loops.
    content["msgtype"] = json!("m.notice");
    content
}

pub(crate) fn request_notice_content(
    owner_direct: bool,
    room: &str,
    root: &str,
    event: &str,
    body: &str,
) -> Value {
    let mut content = reply_content(owner_direct, room, root, body);
    if let Some(relation) = content
        .get_mut("m.relates_to")
        .and_then(Value::as_object_mut)
    {
        relation.remove("m.in_reply_to");
        relation.insert("is_falling_back".into(), json!(false));
    }
    content["org.hagency.request_event_id"] = json!(event);
    content["msgtype"] = json!("m.notice");
    content
}

/// Only canonical plaintext text events enter the model queue. In particular,
/// HTML-looking mentions and edits do not create prompts. Encrypted events carry
/// only routing metadata; the executor holding the Agent's room keys reads them.
pub(crate) fn parse_event(raw: &Value) -> Option<RoutedEvent> {
    if raw["type"] == "m.room.encrypted" {
        return parse_encrypted(raw);
    }
    if raw["type"] != "m.room.message"
        || raw.get("state_key").is_some()
        || raw["content"]["msgtype"].as_str() != Some("m.text")
    {
        return None;
    }
    let c = &raw["content"];
    if c["m.relates_to"]["rel_type"] == "m.replace" {
        return None;
    }
    let event_id = raw["event_id"].as_str()?;
    let room = raw["room_id"].as_str()?;
    let sender = raw["sender"].as_str()?;
    let body = c["body"].as_str()?;
    if !event_id.starts_with('$')
        || !room.starts_with('!')
        || !sender.starts_with('@')
        || event_id.len() > 255
        || room.len() > 255
        || sender.len() > 255
        || body.is_empty()
        || body.len() > 64 * 1024
    {
        return None;
    }
    let mentioned_mxids: BTreeSet<String> = c["m.mentions"]["user_ids"]
        .as_array()
        .map(|ids| {
            ids.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let thread_root = if c["m.relates_to"]["rel_type"] == "m.thread" {
        Some(c["m.relates_to"]["event_id"].as_str()?.to_owned())
    } else {
        None
    };
    Some(RoutedEvent {
        event_id: event_id.into(),
        room_id: room.into(),
        sender_mxid: sender.into(),
        body: body.into(),
        mentioned_mxids,
        thread_root,
        encrypted: false,
        is_edit: false,
    })
}
/// Matrix keeps `m.relates_to` outside the ciphertext, so the sender, Room and
/// thread are known here; the body and mentions are not. Edits and annotations
/// relate to earlier events and never become prompts.
fn parse_encrypted(raw: &Value) -> Option<RoutedEvent> {
    let c = &raw["content"];
    let relation = &c["m.relates_to"];
    if raw.get("state_key").is_some()
        || c["algorithm"] != "m.megolm.v1.aes-sha2"
        || relation["rel_type"] == "m.replace"
        || relation["rel_type"] == "m.annotation"
    {
        return None;
    }
    let event_id = raw["event_id"].as_str()?;
    let room = raw["room_id"].as_str()?;
    let sender = raw["sender"].as_str()?;
    if !event_id.starts_with('$')
        || !room.starts_with('!')
        || !sender.starts_with('@')
        || event_id.len() > 255
        || room.len() > 255
        || sender.len() > 255
    {
        return None;
    }
    let thread_root = if relation["rel_type"] == "m.thread" {
        Some(relation["event_id"].as_str()?.to_owned())
    } else {
        None
    };
    Some(RoutedEvent {
        event_id: event_id.into(),
        room_id: room.into(),
        sender_mxid: sender.into(),
        body: String::new(),
        mentioned_mxids: BTreeSet::new(),
        thread_root,
        encrypted: true,
        is_edit: false,
    })
}
pub(crate) async fn route_controlled(
    inbox: &Inbox,
    t: &TransportStore,
    g: &Gateway,
    cursor: &mut String,
    shared: Option<&(
        crate::domain::DomainStore,
        crate::management_types::ManagementPolicy,
    )>,
    ctx: &QueueContext,
) -> Result<()> {
    let transactions = if cursor.is_empty() {
        inbox.pending().await?
    } else {
        t.routing_candidates_after(cursor, 10).await?
    };
    let mut unavailable_rooms = BTreeSet::new();
    for transaction in transactions {
        if ctx.stopping() {
            break;
        }
        *cursor = transaction.id.clone();
        let mut retry = false;
        for raw in transaction.body["events"].as_array().into_iter().flatten() {
            if ctx.stopping() {
                return Ok(());
            }
            // An encrypted event is routed as metadata for the executor that
            // holds the Agent's Matrix device.
            let Some(event) = parse_event(raw) else {
                continue;
            };
            if t.gitfab_commands()
                && !event.encrypted
                && !event.is_edit
                && crate::orchestrator::is_command(&event.body)
            {
                if t.record_orchestrator_command(&event, transaction.received_at_ms)
                    .await
                    .is_err()
                {
                    ctx.failure("routing_unavailable");
                    retry = true;
                }
                continue;
            }
            let (event_id, room_id, sender) = (
                event.event_id.as_str(),
                event.room_id.as_str(),
                event.sender_mxid.as_str(),
            );
            if let Some((domain, policy)) = shared {
                match tokio::time::timeout(
                    std::time::Duration::from_secs(8),
                    domain.route_shared_event(policy, &event, transaction.received_at_ms, g),
                )
                .await
                {
                    Ok(
                        Ok(())
                        | Err(Error::Unauthorized(_) | Error::Invalid(_) | Error::Conflict(_)),
                    ) => (),
                    _ => retry = true,
                }
            }
            let scopes = match t.routing_scopes(room_id).await {
                Ok(scopes) => scopes,
                Err(_) => {
                    ctx.failure("routing_unavailable");
                    retry = true;
                    continue;
                }
            };
            for scope in scopes {
                if ctx.stopping() {
                    return Ok(());
                }
                if unavailable_rooms.contains(&scope.room_id) {
                    ctx.failure("routing_unavailable");
                    retry = true;
                    continue;
                }
                let observed = tokio::time::timeout(
                    std::time::Duration::from_secs(8),
                    g.delivery(
                        &scope.room_id,
                        &scope.space_id,
                        &scope.owner_mxid,
                        sender,
                        &scope.puppet_mxid,
                    ),
                )
                .await;
                let f = match observed {
                    Ok(Ok(f)) => f,
                    _ => {
                        // No fresh facts were obtained, so this is not proof of
                        // definitive authorization denial. Retain routing intent.
                        unavailable_rooms.insert(scope.room_id.clone());
                        ctx.failure("matrix_state_unavailable");
                        retry = true;
                        continue;
                    }
                };
                if ctx.stopping() {
                    return Ok(());
                }
                let routed = t
                    .ingest_routed_received(
                        &scope.binding_id,
                        event.clone(),
                        &f,
                        transaction.received_at_ms,
                        now_ms(),
                    )
                    .await
                    .map(|_| ());
                match routed {
                    // A permanently rejected message cannot block subsequent
                    // transactions. Storage/overload failures retain the intent.
                    Ok(_) => (),
                    Err(e @ (Error::Unauthorized(_) | Error::Invalid(_) | Error::Conflict(_))) => {
                        inbox
                            .rejected(&transaction.id, event_id, &scope.binding_id, &e.to_string())
                            .await?;
                    }
                    Err(_) => {
                        ctx.failure("routing_unavailable");
                        retry = true;
                    }
                }
            }
        }
        if retry {
            continue;
        }
        // A crash before this write causes an idempotent replay of routing only.
        inbox.routed(&transaction.id).await?;
    }
    Ok(())
}
async fn send_controlled(
    t: &TransportStore,
    g: &Gateway,
    m: &MatrixClient,
    cursor: &mut String,
    ctx: &QueueContext,
) -> Result<()> {
    let mut unavailable_rooms = BTreeSet::new();
    for candidate in t.reply_candidates_after(cursor, 20, now_ms()).await? {
        if ctx.stopping() {
            break;
        }
        *cursor = candidate.id.clone();
        let scope = match t.binding_scope(&candidate.binding_id).await {
            Ok(scope) => scope,
            Err(Error::Unauthorized(_)) => continue,
            Err(e) => return Err(e),
        };
        if unavailable_rooms.contains(&scope.room_id) {
            continue;
        }
        let observed = tokio::time::timeout(
            std::time::Duration::from_secs(8),
            g.delivery(
                &scope.room_id,
                &scope.space_id,
                &scope.owner_mxid,
                &candidate.requester_mxid,
                &scope.puppet_mxid,
            ),
        )
        .await;
        let f = match observed {
            Ok(Ok(f)) => f,
            _ => {
                ctx.failure("matrix_state_unavailable");
                unavailable_rooms.insert(scope.room_id.clone());
                continue;
            }
        };
        if ctx.stopping() {
            break;
        }
        let intent = match t
            .claim_reply_guarded(&candidate.id, &f, now_ms(), Some(ctx.claim_gate()))
            .await
        {
            Ok(intent) => intent,
            Err(Error::Unavailable("worker_stopping")) => return Ok(()),
            Err(Error::Unauthorized(_) | Error::Conflict(_)) => {
                t.block_reply_delivery(&candidate.id, &f, now_ms()).await?;
                continue;
            }
            Err(e) => return Err(e),
        };
        let worker = intent
            .worker_token
            .as_deref()
            .ok_or(Error::Unavailable("missing_sender_claim"))?;
        let content = reply_content(
            scope.space_id.is_empty(),
            &intent.room_id,
            &intent.thread_root,
            &intent.body,
        );
        let outcome = m
            .send(
                &intent.puppet_mxid,
                &intent.room_id,
                &intent.matrix_txn_id,
                content,
            )
            .await;
        if outcome
            .as_ref()
            .is_err_and(|e| !matches!(e, Error::Conflict("matrix_permission_missing")))
        {
            ctx.failure("matrix_send_unavailable");
        }
        if matches!(
            outcome,
            Err(Error::Conflict(
                "matrix_permission_missing" | "matrix_event_too_large"
            ))
        ) {
            t.confirm_reply_permission_denied(&intent.id, worker, now_ms())
                .await?;
        } else {
            t.confirm_reply(
                &intent.id,
                worker,
                outcome.as_ref().ok().map(String::as_str),
                now_ms(),
            )
            .await?;
        }
    }
    Ok(())
}
async fn send_pause_notices_controlled(
    t: &TransportStore,
    g: &Gateway,
    m: &MatrixClient,
    cursor: &mut String,
    ctx: &QueueContext,
) -> Result<()> {
    let mut unavailable_rooms = BTreeSet::new();
    for candidate in t.pause_notice_candidates(cursor, now_ms()).await? {
        if ctx.stopping() {
            break;
        }
        *cursor = candidate.id.clone();
        let scope = match t.pause_notice_scope(&candidate.binding_id).await {
            Ok(scope) => scope,
            Err(Error::Unauthorized(_)) => continue,
            Err(e) => return Err(e),
        };
        if unavailable_rooms.contains(&scope.room_id) {
            continue;
        }
        let observed = tokio::time::timeout(
            std::time::Duration::from_secs(8),
            g.delivery(
                &scope.room_id,
                &scope.space_id,
                &scope.owner_mxid,
                &candidate.requester_mxid,
                &scope.puppet_mxid,
            ),
        )
        .await;
        let f = match observed {
            Ok(Ok(f)) => f,
            _ => {
                ctx.failure("matrix_state_unavailable");
                unavailable_rooms.insert(scope.room_id.clone());
                continue;
            }
        };
        if ctx.stopping() {
            break;
        }
        let notice = match t
            .claim_pause_notice_guarded(&candidate.id, &f, now_ms(), Some(ctx.claim_gate()))
            .await
        {
            Ok(n) => n,
            Err(Error::Unavailable("worker_stopping")) => return Ok(()),
            Err(Error::Conflict(_) | Error::Unauthorized(_)) => continue,
            Err(e) => return Err(e),
        };
        let worker = notice
            .worker_token
            .as_deref()
            .ok_or(Error::Unavailable("missing_sender_claim"))?;
        let content = pause_notice_content(
            scope.space_id.is_empty(),
            &scope.room_id,
            &notice.thread_root,
        );
        let outcome = m
            .send(
                &scope.puppet_mxid,
                &scope.room_id,
                &notice.matrix_txn_id,
                content,
            )
            .await;
        if outcome
            .as_ref()
            .is_err_and(|e| !matches!(e, Error::Conflict("matrix_permission_missing")))
        {
            ctx.failure("matrix_send_unavailable");
        }
        t.confirm_pause_notice(&notice.id, worker, &outcome, now_ms())
            .await?;
    }
    Ok(())
}
async fn send_request_notices_controlled(
    t: &TransportStore,
    g: &Gateway,
    m: &MatrixClient,
    cursor: &mut String,
    ctx: &QueueContext,
) -> Result<()> {
    let mut unavailable_rooms = BTreeSet::new();
    for candidate in t.request_notice_candidates(cursor, now_ms()).await? {
        if ctx.stopping() {
            break;
        }
        *cursor = candidate.id.clone();
        let scope = match t.binding_scope(&candidate.binding_id).await {
            Ok(scope) => scope,
            Err(Error::Unauthorized(_)) => continue,
            Err(e) => return Err(e),
        };
        if unavailable_rooms.contains(&scope.room_id) {
            continue;
        }
        let observed = tokio::time::timeout(
            std::time::Duration::from_secs(8),
            g.delivery(
                &scope.room_id,
                &scope.space_id,
                &scope.owner_mxid,
                &candidate.requester_mxid,
                &scope.puppet_mxid,
            ),
        )
        .await;
        let f = match observed {
            Ok(Ok(f)) => f,
            _ => {
                ctx.failure("matrix_state_unavailable");
                unavailable_rooms.insert(scope.room_id.clone());
                continue;
            }
        };
        if ctx.stopping() {
            break;
        }
        let notice = match t
            .claim_request_notice_guarded(&candidate.id, &f, now_ms(), Some(ctx.claim_gate()))
            .await
        {
            Ok(n) => n,
            Err(Error::Unavailable("worker_stopping")) => return Ok(()),
            Err(Error::Conflict(_) | Error::Unauthorized(_)) => continue,
            Err(e) => return Err(e),
        };
        let worker = notice
            .worker_token
            .as_deref()
            .ok_or(Error::Unavailable("missing_sender_claim"))?;
        let content = serde_json::from_str(
            notice
                .content
                .as_deref()
                .ok_or(Error::Unavailable("request_notice_payload_missing"))?,
        )
        .map_err(|_| Error::Unavailable("request_notice_payload_invalid"))?;
        let outcome = m
            .send(
                &scope.puppet_mxid,
                &scope.room_id,
                &notice.matrix_txn_id,
                content,
            )
            .await;
        if outcome
            .as_ref()
            .is_err_and(|e| !matches!(e, Error::Conflict("matrix_permission_missing")))
        {
            ctx.failure("matrix_send_unavailable");
        }
        t.confirm_request_notice(&notice.id, worker, &outcome, now_ms())
            .await?;
    }
    Ok(())
}
async fn send_processing_controlled(
    t: &TransportStore,
    g: &Gateway,
    m: &MatrixClient,
    cursor: &mut String,
    ctx: &QueueContext,
) -> Result<()> {
    let mut unavailable_rooms = BTreeSet::new();
    for candidate in t.processing_candidates(cursor, 20, now_ms()).await? {
        if ctx.stopping() {
            break;
        }
        *cursor = candidate.id.clone();
        let scope = match t.binding_scope(&candidate.binding_id).await {
            Ok(scope) => scope,
            Err(Error::Unauthorized(_)) => continue,
            Err(e) => return Err(e),
        };
        if unavailable_rooms.contains(&scope.room_id) {
            continue;
        }
        let observed = tokio::time::timeout(
            std::time::Duration::from_secs(8),
            g.delivery(
                &scope.room_id,
                &scope.space_id,
                &scope.owner_mxid,
                &candidate.requester_mxid,
                &scope.puppet_mxid,
            ),
        )
        .await;
        let f = match observed {
            Ok(Ok(f)) => f,
            _ => {
                ctx.failure("matrix_state_unavailable");
                unavailable_rooms.insert(scope.room_id.clone());
                continue;
            }
        };
        if ctx.stopping() {
            break;
        }
        let intent = match t
            .claim_processing_guarded(&candidate.id, &f, now_ms(), Some(ctx.claim_gate()))
            .await
        {
            Ok(intent) => intent,
            Err(Error::Unavailable("worker_stopping")) => return Ok(()),
            Err(Error::Unauthorized(_) | Error::Conflict(_)) => {
                t.block_processing(&candidate.id, &f, now_ms()).await?;
                continue;
            }
            Err(e) => return Err(e),
        };
        let worker = intent
            .worker_token
            .as_deref()
            .ok_or(Error::Unavailable("missing_sender_claim"))?;
        let outcome = m
            .send_processing(
                &intent.puppet_mxid,
                &intent.room_id,
                &intent.matrix_txn_id,
                intent.content.clone(),
            )
            .await;
        if outcome
            .as_ref()
            .is_err_and(|e| !matches!(e, Error::Conflict("matrix_permission_missing")))
        {
            ctx.failure("matrix_send_unavailable");
        }
        let denied = matches!(outcome, Err(Error::Conflict("matrix_permission_missing")));
        t.confirm_processing(
            &intent.id,
            worker,
            outcome.as_ref().ok().map(String::as_str),
            denied,
            now_ms(),
        )
        .await?;
    }
    Ok(())
}
#[cfg(test)]
pub(crate) async fn route(
    inbox: &Inbox,
    t: &TransportStore,
    g: &Gateway,
    cursor: &mut String,
) -> Result<()> {
    route_with_shared(inbox, t, g, cursor, None).await
}
#[cfg(test)]
pub(crate) async fn route_with_shared(
    inbox: &Inbox,
    t: &TransportStore,
    g: &Gateway,
    cursor: &mut String,
    shared: Option<&(
        crate::domain::DomainStore,
        crate::management_types::ManagementPolicy,
    )>,
) -> Result<()> {
    let runtime = WorkerRuntime::default();
    let ctx = runtime.queue("test");
    let result = route_controlled(inbox, t, g, cursor, shared, &ctx).await;
    runtime.begin_shutdown();
    result
}
#[cfg(test)]
pub(crate) async fn send(
    t: &TransportStore,
    g: &Gateway,
    m: &MatrixClient,
    cursor: &mut String,
) -> Result<()> {
    let runtime = WorkerRuntime::default();
    let ctx = runtime.queue("test");
    let result = send_controlled(t, g, m, cursor, &ctx).await;
    runtime.begin_shutdown();
    result
}
#[cfg(test)]
pub(crate) async fn send_request_notices(
    t: &TransportStore,
    g: &Gateway,
    m: &MatrixClient,
    cursor: &mut String,
) -> Result<()> {
    let runtime = WorkerRuntime::default();
    let ctx = runtime.queue("test");
    let result = send_request_notices_controlled(t, g, m, cursor, &ctx).await;
    runtime.begin_shutdown();
    result
}
#[cfg(test)]
pub(crate) async fn send_processing(
    t: &TransportStore,
    g: &Gateway,
    m: &MatrixClient,
    cursor: &mut String,
) -> Result<()> {
    let runtime = WorkerRuntime::default();
    let ctx = runtime.queue("test");
    let result = send_processing_controlled(t, g, m, cursor, &ctx).await;
    runtime.begin_shutdown();
    result
}
#[cfg(test)]
pub(crate) fn start(
    inbox: Inbox,
    t: TransportStore,
    g: Gateway,
    m: MatrixClient,
    shared: Option<(
        crate::domain::DomainStore,
        crate::management_types::ManagementPolicy,
    )>,
) -> tokio::task::JoinHandle<()> {
    start_shared_controlled(inbox, t, g, m, shared, WorkerRuntime::default())
}
/// `shared`: the Domain and management policy when pooled Agents execute here.
pub(crate) fn start_shared_controlled(
    inbox: Inbox,
    t: TransportStore,
    g: Gateway,
    m: MatrixClient,
    shared: Option<(
        crate::domain::DomainStore,
        crate::management_types::ManagementPolicy,
    )>,
    control: WorkerRuntime,
) -> tokio::task::JoinHandle<()> {
    start_shared_with_interval(
        inbox,
        t,
        g,
        m,
        shared,
        control,
        std::time::Duration::from_secs(1),
    )
}

pub(crate) fn start_shared_with_interval(
    inbox: Inbox,
    t: TransportStore,
    g: Gateway,
    m: MatrixClient,
    shared: Option<(
        crate::domain::DomainStore,
        crate::management_types::ManagementPolicy,
    )>,
    control: WorkerRuntime,
    poll_interval: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut route_cursor = String::new();
        let mut reply_cursor = String::new();
        let mut processing_cursor = String::new();
        let mut pause_cursor = String::new();
        let mut request_cursor = String::new();
        let mut progress_cursor = String::new();
        let mut shared_reply_cursor = String::new();
        // Each durable queue advances on its own clock. A slow Matrix lookup
        // or retry in one queue must not stall intake or another queue's replies.
        // These futures are owned by the parent task, so aborting it drops all
        // in-flight work together rather than leaking detached workers.
        macro_rules! worker_loop {
            ($name:literal, $wake:expr, $ctx:ident, $pass:expr) => {
                async {
                    let $ctx = control.queue($name);
                    let mut interval = tokio::time::interval(poll_interval);
                    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    loop {
                        tokio::select! {
                            biased;
                            _ = control.stopped() => break,
                            _ = $wake => {},
                            _ = interval.tick() => {},
                        }
                        if $ctx.stopping() {
                            break;
                        }
                        let result = $pass.await;
                        $ctx.finish(&result);
                    }
                }
            };
        }
        tokio::join!(
            worker_loop!(
                "dispatch_expiry",
                std::future::pending::<()>(),
                ctx,
                async { t.invalidate_stale_dispatches(now_ms()).await.map(|_| ()) }
            ),
            worker_loop!(
                "matrix_device_expiry",
                std::future::pending::<()>(),
                ctx,
                t.revoke_stale_matrix_devices(&m)
            ),
            worker_loop!(
                "routing",
                inbox.routing_wakeup.notified(),
                ctx,
                route_controlled(&inbox, &t, &g, &mut route_cursor, shared.as_ref(), &ctx)
            ),
            worker_loop!(
                "replies",
                t.wakeups.replies.notified(),
                ctx,
                send_controlled(&t, &g, &m, &mut reply_cursor, &ctx)
            ),
            worker_loop!(
                "processing",
                t.wakeups.processing.notified(),
                ctx,
                send_processing_controlled(&t, &g, &m, &mut processing_cursor, &ctx)
            ),
            worker_loop!(
                "pause_notices",
                t.wakeups.pause_notices.notified(),
                ctx,
                send_pause_notices_controlled(&t, &g, &m, &mut pause_cursor, &ctx)
            ),
            worker_loop!(
                "request_notices",
                t.wakeups.request_notices.notified(),
                ctx,
                send_request_notices_controlled(&t, &g, &m, &mut request_cursor, &ctx)
            ),
            worker_loop!(
                "progress_status",
                t.wakeups.progress.notified(),
                ctx,
                crate::transport::progress_status::send_progress(
                    &t,
                    &g,
                    &m,
                    &mut progress_cursor,
                    &ctx
                )
            ),
            async {
                if let Some((domain, policy)) = &shared {
                    worker_loop!(
                        "shared_replies",
                        domain.shared_reply_wakeup.notified(),
                        ctx,
                        domain.send_shared_replies(policy, &g, &m, &mut shared_reply_cursor)
                    )
                    .await;
                } else {
                    control.stopped().await;
                }
            }
        );
    })
}
#[cfg(test)]
pub(crate) fn start_cleanup(
    domain: crate::domain::DomainStore,
    g: Gateway,
    m: MatrixClient,
    management: Option<crate::management_types::ManagementPolicy>,
) -> tokio::task::JoinHandle<()> {
    start_cleanup_controlled(domain, g, m, management, WorkerRuntime::default())
}
pub(crate) fn start_cleanup_controlled(
    domain: crate::domain::DomainStore,
    g: Gateway,
    m: MatrixClient,
    management: Option<crate::management_types::ManagementPolicy>,
    control: WorkerRuntime,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let ctx = control.queue("membership");
        let mut cursor = String::new();
        let mut cleanup_cursor = (String::new(), String::new());
        let mut identity_cursor = String::new();
        let mut managed_matrix_cursor = String::new();
        let mut shared_room_cursor = String::new();
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {biased; _=control.stopped()=>break,_=interval.tick()=>{}}
            if ctx.stopping() {
                break;
            }
            // A cancelled transaction can replace the DomainStore connection
            // and release its session lock. Never cache leadership across ticks.
            match domain.try_membership_controller().await {
                Ok(true) => {}
                Ok(false) => {
                    ctx.finish(&Ok(()));
                    continue;
                }
                Err(error) => {
                    ctx.finish(&Err(error));
                    continue;
                }
            }
            if let Ok(ids) = domain
                .shared_room_candidates(&shared_room_cursor)
                .await
                .inspect_err(|_| ctx.failure("shared_room_candidates_unavailable"))
            {
                if ids.is_empty() {
                    shared_room_cursor.clear();
                }
                for id in ids {
                    shared_room_cursor = id.clone();
                    let _ = domain
                        .reconcile_shared_room(&id, &g, &m)
                        .await
                        .inspect_err(|error| ctx.observe_error(error));
                }
            }
            if domain.revoke_shared_crypto_devices(&m).await.is_err() {
                ctx.failure("shared_crypto_revocation_failed");
            }
            if management
                .as_ref()
                .is_some_and(|p| p.agent_runtime_provisioning())
                && domain.sweep_managed_runtime().await.is_err()
            {
                ctx.failure("managed_runtime_sweep_failed");
            }
            // Uncertain shared attempts are time-bounded even with no executor.
            // The sweep logs each attempt it could not stop; the pass fails.
            if domain.sweep_shared_attempt_timeouts().await.is_err() {
                ctx.failure("shared_attempt_timeouts_failed");
            }
            if let Ok(ids) = domain
                .managed_matrix_candidates(&managed_matrix_cursor, 20)
                .await
                .inspect_err(|_| ctx.failure("managed_matrix_candidates_unavailable"))
            {
                if ids.is_empty() {
                    managed_matrix_cursor.clear();
                }
                for id in ids {
                    managed_matrix_cursor = id.clone();
                    let _ = domain
                        .reconcile_managed_agent_matrix(&id, &g, &m, management.as_ref())
                        .await
                        .inspect_err(|error| ctx.observe_error(error));
                }
            }
            let agents = domain
                .identity_provisioning_candidates(&identity_cursor, 20)
                .await;
            if let Ok(agents) = agents {
                for agent in agents {
                    identity_cursor = agent.id.clone();
                    if ctx.stopping() {
                        return;
                    }
                    let result = async {
                        m.provision_identity(&agent).await?;
                        domain
                            .confirm_identity_provisioned(&agent.id, agent.generation)
                            .await
                            .inspect_err(|error| ctx.observe_error(error))
                    }
                    .await;
                    if result.is_err() {
                        ctx.failure("identity_provision_unavailable");
                    }
                }
            } else {
                ctx.failure("identity_candidates_unavailable");
            }
            // Fair full cursor sweep includes already-left bindings. Matrix can
            // finish a timed-out join after retirement was locally confirmed.
            if let Ok(scopes) = domain.reconciliation_scopes(&cursor, 20).await {
                if scopes.is_empty() {
                    cursor.clear();
                }
                for scope in scopes {
                    if ctx.stopping() {
                        return;
                    }
                    let (Some(binding), Some(room), Some(space), Some(generation)) = (
                        scope.binding_id.as_deref(),
                        scope.room_id.as_deref(),
                        scope.space_id.as_deref(),
                        scope.binding_generation,
                    ) else {
                        continue;
                    };
                    cursor = binding.to_owned();
                    if matches!(
                        scope.binding_state.as_deref(),
                        Some("active" | "joining" | "suspended")
                    ) {
                        let Ok(Ok(facts)) = tokio::time::timeout(
                            std::time::Duration::from_secs(8),
                            g.room(room, space, &scope.owner_mxid, Some(&scope.puppet_mxid)),
                        )
                        .await
                        else {
                            ctx.failure("matrix_state_unavailable");
                            continue;
                        };
                        // Revocation precedes Matrix departure and survives logout
                        // and transient failures. Cleanup re-reads its generation.
                        if domain
                            .retire_membership_loss_trusted(binding, generation, &facts, now_ms())
                            .await
                            .inspect_err(|error| ctx.observe_error(error))
                            .is_err()
                        {
                            continue;
                        }
                        if scope.binding_state.as_deref() != Some("joining") {
                            continue;
                        }
                    }
                    if scope.binding_state.as_deref() != Some("joining") {
                        // A fresh generation check keeps a stale terminal sweep
                        // from issuing leave after the owner requested rebind.
                        if !domain
                            .departure_desired_trusted(binding, generation)
                            .await
                            .inspect_err(|error| ctx.observe_error(error))
                            .unwrap_or(false)
                        {
                            continue;
                        }
                        let Ok(facts) = g
                            .room(room, space, &scope.owner_mxid, Some(&scope.puppet_mxid))
                            .await
                            .inspect_err(|error| ctx.observe_error(error))
                        else {
                            ctx.failure("matrix_state_unavailable");
                            continue;
                        };
                        // Recheck after the Matrix GET; an owner may have rebound
                        // a terminal scope while that observation was in flight.
                        if !domain
                            .departure_desired_trusted(binding, generation)
                            .await
                            .inspect_err(|error| ctx.observe_error(error))
                            .unwrap_or(false)
                        {
                            continue;
                        }
                        if facts.puppet_in_room
                            && m.leave(&scope.puppet_mxid, room)
                                .await
                                .inspect_err(|error| ctx.observe_error(error))
                                .is_err()
                        {
                            continue;
                        }
                        if let Ok(observed) = g
                            .room(room, space, &scope.owner_mxid, Some(&scope.puppet_mxid))
                            .await
                            .inspect_err(|error| ctx.observe_error(error))
                        {
                            let _ = domain
                                .confirm_left_trusted(binding, generation, &observed, now_ms())
                                .await
                                .inspect_err(|error| ctx.observe_error(error));
                        }
                        continue;
                    }
                    if g.service_invited(room)
                        .await
                        .inspect_err(|error| ctx.observe_error(error))
                        .unwrap_or(false)
                    {
                        let _ = m
                            .join_invited_service(room)
                            .await
                            .inspect_err(|error| ctx.observe_error(error));
                    }
                    let Ok(facts) = g
                        .room(room, space, &scope.owner_mxid, Some(&scope.puppet_mxid))
                        .await
                        .inspect_err(|error| ctx.observe_error(error))
                    else {
                        continue;
                    };
                    let Ok(agent) = domain
                        .verify_provisioning_trusted(binding, generation, &facts, false, now_ms())
                        .await
                        .inspect_err(|error| ctx.observe_error(error))
                    else {
                        continue;
                    };
                    if !facts.puppet_in_room {
                        let Ok(invited) = g
                            .puppet_invited(room, &scope.puppet_mxid)
                            .await
                            .inspect_err(|error| ctx.observe_error(error))
                        else {
                            continue;
                        };
                        if m.provision(&agent, room, !invited)
                            .await
                            .inspect_err(|error| ctx.observe_error(error))
                            .is_err()
                        {
                            continue;
                        }
                    }
                    if let Ok(observed) = g
                        .room(room, space, &scope.owner_mxid, Some(&scope.puppet_mxid))
                        .await
                        .inspect_err(|error| ctx.observe_error(error))
                    {
                        let _ = domain
                            .verify_provisioning_trusted(
                                binding,
                                generation,
                                &observed,
                                true,
                                now_ms(),
                            )
                            .await
                            .inspect_err(|error| ctx.observe_error(error));
                    }
                }
            } else {
                ctx.failure("membership_scopes_unavailable");
            }
            let Ok(scopes) = domain
                .cleanup_scopes_after(&cleanup_cursor.0, &cleanup_cursor.1, 20)
                .await
            else {
                ctx.finish(&Err(Error::Unavailable("cleanup_scopes_unavailable")));
                continue;
            };
            if scopes.is_empty() {
                cleanup_cursor = (String::new(), String::new());
            }
            for scope in scopes {
                if ctx.stopping() {
                    return;
                }
                cleanup_cursor = (
                    scope.agent_id.clone(),
                    scope.binding_id.clone().unwrap_or_default(),
                );
                let Some(binding) = scope.binding_id.as_deref() else {
                    let _ = domain
                        .confirm_retired_trusted(&scope.agent_id, scope.agent_generation, now_ms())
                        .await
                        .inspect_err(|error| ctx.observe_error(error));
                    continue;
                };
                let (Some(room), Some(space), Some(generation)) = (
                    scope.room_id.as_deref(),
                    scope.space_id.as_deref(),
                    scope.binding_generation,
                ) else {
                    continue;
                };
                let Ok(mut facts) = g
                    .room(room, space, &scope.owner_mxid, Some(&scope.puppet_mxid))
                    .await
                    .inspect_err(|error| ctx.observe_error(error))
                else {
                    continue;
                };
                if !domain
                    .departure_desired_trusted(binding, generation)
                    .await
                    .inspect_err(|error| ctx.observe_error(error))
                    .unwrap_or(false)
                {
                    continue;
                }
                if facts.puppet_in_room {
                    if m.leave(&scope.puppet_mxid, room)
                        .await
                        .inspect_err(|error| ctx.observe_error(error))
                        .is_err()
                    {
                        continue;
                    }
                    let Ok(observed) = g
                        .room(room, space, &scope.owner_mxid, Some(&scope.puppet_mxid))
                        .await
                        .inspect_err(|error| ctx.observe_error(error))
                    else {
                        continue;
                    };
                    facts = observed;
                }
                let _ = domain
                    .confirm_left_trusted(binding, generation, &facts, now_ms())
                    .await
                    .inspect_err(|error| ctx.observe_error(error));
            }
            ctx.finish(&Ok(()));
        }
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn durable_reply_root_preserves_flat_dm_and_historical_threads() {
        let flat = reply_content(true, "!dm:x", "!dm:x", "reply");
        assert_eq!(flat, json!({"msgtype":"m.text","body":"reply"}));
        let legacy = reply_content(true, "!dm:x", "$original", "reply");
        assert_eq!(legacy["m.relates_to"]["rel_type"], "m.thread");
        assert_eq!(legacy["m.relates_to"]["event_id"], "$original");
        assert_eq!(
            legacy,
            reply_content(false, "!project:x", "$original", "reply")
        );
        assert_eq!(legacy, reply_content(true, "!dm:x", "$original", "reply"));
    }
    #[test]
    fn paused_service_feedback_is_a_notice_and_never_routes_back_to_inference() {
        let flat = pause_notice_content(true, "!dm:x", "!dm:x");
        assert_eq!(flat["msgtype"], "m.notice");
        assert!(flat.get("m.relates_to").is_none());
        assert!(flat.get("m.mentions").is_none());
        let threaded = pause_notice_content(false, "!room:x", "$request");
        assert_eq!(threaded["m.relates_to"]["event_id"], "$request");
        let raw = json!({"type":"m.room.message","event_id":"$notice","room_id":"!room:x","sender":"@external-bot:x","content":threaded});
        assert!(parse_event(&raw).is_none());
    }
    #[test]
    fn request_feedback_replies_to_exact_event_without_triggering_other_agents() {
        for owner_direct in [false, true] {
            let content = request_notice_content(
                owner_direct,
                "!room:x",
                if owner_direct { "!room:x" } else { "$thread" },
                "$request",
                crate::transport::request_notices::body("failed"),
            );
            assert_eq!(content["msgtype"], "m.notice");
            assert_eq!(content["org.hagency.request_event_id"], "$request");
            assert!(content["m.relates_to"].get("m.in_reply_to").is_none());
            if !owner_direct {
                assert_eq!(content["m.relates_to"]["event_id"], "$thread");
            }
            assert!(parse_event(&json!({"type":"m.room.message","event_id":"$notice","room_id":"!room:x","sender":"@bot:x","content":content})).is_none());
        }
    }
    #[test]
    fn canonical_mentions_and_threads_only() {
        let raw = json!({"type":"m.room.message","event_id":"$e","room_id":"!r:x","sender":"@u:x",
            "content":{"msgtype":"m.text","body":"hello","formatted_body":"<a href=\"https://matrix.to/#/@bot:x\">bot</a>"}});
        assert!(parse_event(&raw).unwrap().mentioned_mxids.is_empty());
        let mut mention = raw.clone();
        mention["content"]["m.mentions"] = json!({"user_ids":["@bot:x"]});
        mention["content"]["m.relates_to"] = json!({"rel_type":"m.thread","event_id":"$root"});
        let parsed = parse_event(&mention).unwrap();
        assert!(parsed.mentioned_mxids.contains("@bot:x"));
        assert_eq!(parsed.thread_root.as_deref(), Some("$root"));
        mention["content"]["m.relates_to"]["rel_type"] = json!("m.replace");
        assert!(parse_event(&mention).is_none());
        let mut encrypted = raw;
        encrypted["type"] = json!("m.room.encrypted");
        assert!(parse_event(&encrypted).is_none());
    }
    #[test]
    fn encrypted_events_carry_only_cleartext_routing_metadata() {
        let mut raw = json!({"type":"m.room.encrypted","event_id":"$e","room_id":"!r:x","sender":"@u:x",
            "content":{"algorithm":"m.megolm.v1.aes-sha2","ciphertext":"opaque","sender_key":"k","session_id":"s","device_id":"D"}});
        let parsed = parse_event(&raw).unwrap();
        assert!(parsed.encrypted && parsed.body.is_empty() && parsed.mentioned_mxids.is_empty());
        assert_eq!(parsed.thread_root, None);
        raw["content"]["m.relates_to"] = json!({"rel_type":"m.thread","event_id":"$root"});
        assert_eq!(
            parse_event(&raw).unwrap().thread_root.as_deref(),
            Some("$root")
        );
        for ignored in ["m.replace", "m.annotation"] {
            raw["content"]["m.relates_to"]["rel_type"] = json!(ignored);
            assert!(parse_event(&raw).is_none(), "{ignored}");
        }
        raw["content"] = json!({"algorithm":"m.olm.v1.curve25519-aes-sha2","ciphertext":{}});
        assert!(parse_event(&raw).is_none());
    }
}

#[cfg(test)]
#[path = "worker_fairness_tests.rs"]
mod fairness_tests;
