//! Authenticated, finite permission requests bound to one running work item.
use super::*;
use crate::management_allocation_types::valid_digest;
use serde::Deserialize;
use serde_json::{Value, json};
#[path = "management_shared_chat_status.rs"]
mod chat_status;
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RegisterApproval {
    authority: SharedActivityRef,
    work_id: String,
    work_digest: String,
    id: String,
    request: Value,
    remaining_ms: i64,
    /// The person who sent the message answers this request. The resource
    /// owner is neither asked nor shown it. Daemons that omit this keep the
    /// owner's (and for delegable requests the manager's) decision.
    #[serde(default)]
    requester_decides: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TakeApproval {
    authority: SharedActivityRef,
    id: String,
    digest: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApprovalQuery {
    room_id: Option<String>,
    execution_thread: Option<String>,
    room_allowance_after: Option<String>,
}
/// That the reader sent `event_id`, a message of theirs in `room_id`, again
/// to `agents` (their Matrix IDs) as `copy_event_id`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SentAgain {
    room_id: String,
    event_id: String,
    copy_event_id: String,
    agents: Vec<String>,
}
#[derive(QueryableByName)]
struct Agent {
    #[diesel(sql_type=Text)]
    mxid: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DecideApproval {
    id: String,
    digest: String,
    decision: String,
}
#[derive(QueryableByName)]
struct Row {
    #[diesel(sql_type=Text)]
    id: String,
    #[diesel(sql_type=Text)]
    work_id: String,
    #[diesel(sql_type=Text)]
    runtime_id: String,
    #[diesel(sql_type=Text)]
    owner_user_id: String,
    #[diesel(sql_type=Text)]
    requester_mxid: String,
    #[diesel(sql_type=Text)]
    payload: String,
    #[diesel(sql_type=Text)]
    digest: String,
    #[diesel(sql_type=BigInt)]
    expires_at_ms: i64,
    #[diesel(sql_type=Nullable<Text>)]
    decision: Option<String>,
    #[diesel(sql_type=Nullable<Bool>)]
    decision_by_owner: Option<bool>,
    #[diesel(sql_type=Bool)]
    consumed: bool,
    #[diesel(sql_type=Nullable<Text>)]
    decided_by_mxid: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EncryptedRequest {
    encrypted: EncryptedDetails,
    session_allowed: bool,
    manager_can_decide: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EncryptedDetails {
    algorithm: String,
    request_digest: String,
    device_id: String,
}
fn encrypted_request(request: &Value) -> Result<EncryptedRequest> {
    let value: EncryptedRequest = serde_json::from_value(request.clone())
        .map_err(|_| Error::Invalid("invalid_encrypted_approval"))?;
    if value.encrypted.algorithm != "m.olm.v1.curve25519-aes-sha2"
        || !valid_digest(&value.encrypted.request_digest)
        || !value.encrypted.device_id.starts_with("HAGE2EE")
        || value.encrypted.device_id.len() > 64
        || !value
            .encrypted
            .device_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric())
    {
        return Err(Error::Invalid("invalid_encrypted_approval"));
    }
    let _ = (value.session_allowed, value.manager_can_decide);
    Ok(value)
}
// Claude and Octos permission callbacks have their own closed schema. They never use
// question cards. The funding owner authorizes the native tool, unless the
// owner's daemon asked that the person who sent the message decides it.
fn plain_request_runtime(request: &Value, requester_decides: bool) -> Result<&'static str> {
    let invalid = || Error::Invalid("invalid_permission_request");
    if matches!(
        request["method"].as_str(),
        Some(
            "item/commandExecution/requestApproval"
                | "item/fileChange/requestApproval"
                | "item/permissions/requestApproval"
        )
    ) {
        if !request["params"].is_object()
            || !request["sessionAllowed"].is_boolean()
            || !request["managerCanDecide"].is_boolean()
            || ["threadId", "turnId", "itemId"].iter().any(|k| {
                request["params"][k]
                    .as_str()
                    .is_none_or(|s| s.is_empty() || s.len() > 255)
            })
        {
            return Err(invalid());
        }
        return Ok("codex");
    }
    let object = request.as_object().ok_or_else(invalid)?;
    let params = request["params"].as_object().ok_or_else(invalid)?;
    let runtime = match request["method"].as_str() {
        Some("claude/can_use_tool") => "claude",
        Some("octos/can_use_tool") => "octos",
        Some("antigravity/can_use_tool") => "antigravity",
        _ => return Err(invalid()),
    };
    if request["sessionAllowed"] != false
        || request["managerCanDecide"] != requester_decides
        || object.len() != 5
        || object.keys().any(|k| {
            !matches!(
                k.as_str(),
                "id" | "method" | "params" | "sessionAllowed" | "managerCanDecide"
            )
        })
        || params.len() != 3
        || params
            .keys()
            .any(|k| !matches!(k.as_str(), "sessionId" | "toolName" | "input"))
        || !params["input"].is_object()
        || [&request["id"], &params["sessionId"], &params["toolName"]]
            .iter()
            .any(|v| {
                v.as_str().is_none_or(|s| {
                    s.is_empty() || s.len() > 255 || s.chars().any(char::is_control)
                })
            })
    {
        return Err(invalid());
    }
    Ok(runtime)
}
/// A request the sender answers names that person as `deciderMxid`. Only they
/// see it and decide it; the owner's daemon still takes the decision.
fn requester_decides(payload: &Value) -> bool {
    payload.get("deciderMxid").is_some()
}
fn may_read(a: &Row, payload: &Value, p: &Principal) -> bool {
    if requester_decides(payload) {
        return a.requester_mxid == p.mxid && payload["deciderMxid"] == p.mxid.as_str();
    }
    a.owner_user_id == p.user_id || a.requester_mxid == p.mxid
}
fn may_decide(a: &Row, payload: &Value, p: &Principal) -> bool {
    if requester_decides(payload) {
        return may_read(a, payload, p) && payload["request"]["managerCanDecide"] == true;
    }
    a.owner_user_id == p.user_id
        || (a.requester_mxid == p.mxid && payload["request"]["managerCanDecide"] == true)
}
async fn row(db: &mut AsyncPgConnection, id: &str, lock: bool) -> Result<Row> {
    let locking = if lock { " FOR UPDATE" } else { "" };
    sql_query(format!(
        "SELECT * FROM hagency_agent_v1.management_shared_approvals WHERE id=$1{locking}"
    ))
    .bind::<Text, _>(id)
    .get_result(db)
    .await
    .map_err(hidden)
}
async fn live_request(db: &mut AsyncPgConnection, a: &Row, server: &str, now: i64) -> Result<bool> {
    let r = runtime(db, &a.runtime_id).await?;
    let w = work_row(db, &a.work_id).await?;
    let original = original(db, &r).await?;
    let c = command(&r, server)?;
    Ok(a.expires_at_ms > now
        && !a.consumed
        && w.state == "started"
        && w.runtime_id == r.id
        && r.state == "qualified"
        && r.activity_until_ms > now
        && current(db, &r, &original, &c, now).await?)
}
impl DomainStore {
    pub async fn register_shared_approval(
        &self,
        p: &Principal,
        input: RegisterApproval,
    ) -> Result<Value> {
        key(&input.id)?;
        key(&input.work_id)?;
        if !(1..=120_000).contains(&input.remaining_ms)
            || serde_json::to_vec(&input.request).map_or(true, |v| v.len() > 64 * 1024)
        {
            return Err(Error::Invalid("invalid_permission_request"));
        }
        let request = &input.request;
        let encrypted = if request.get("encrypted").is_some() {
            Some(encrypted_request(request)?)
        } else {
            None
        };
        let request_runtime = if encrypted.is_none() {
            Some(plain_request_runtime(request, input.requester_decides)?)
        } else {
            None
        };
        self.db.write_transaction(async|db:&mut AsyncPgConnection|{
   let now=clock(db).await?;let r=runtime(db,&input.authority.runtime_command_id).await?;
   let c=require_activity(db,p,&r,&input.authority,&self.server,now).await?;
   if request_runtime.is_some_and(|runtime| runtime!=c.runtime)
    || matches!(c.runtime, "claude" | "octos" | "antigravity") && (request["sessionAllowed"]!=false || request["managerCanDecide"]!=input.requester_decides)
    // The sender may only be given requests the daemon already limits to the
    // Agent's own folder or the sandboxed native tool.
    || input.requester_decides && request["managerCanDecide"]!=true {
    return Err(Error::Invalid("invalid_permission_request"));
   }
   let raw:Value=decode(&r.payload)?;
   if raw["toolPolicy"]["mode"]!="standard" {return Err(Error::Unauthorized("approval_mode_required"));}
   let w=work_row(db,&input.work_id).await?;let work=item(&w,&r)?;
   if work.encrypted!=encrypted.is_some() {return Err(Error::Invalid("encrypted_approval_required"));}
   if let Some(e)=&encrypted {
    let (device,generation)=device(p)?;
    if !sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.executor_matrix_devices WHERE scope_id=$1 AND executor_device_id=$2 AND executor_generation=$3 AND device_id=$4 AND kind='shared' AND NOT revoked AND NOT retiring) AS matched").bind::<Text,_>(&r.assignment_id).bind::<Text,_>(device).bind::<BigInt,_>(generation).bind::<Text,_>(&e.encrypted.device_id).get_result::<Flag>(db).await?.matched {return Err(Error::Unauthorized("encrypted_approval_device_changed"));}
   }
   if w.state!="started" || w.digest!=input.work_digest {return Err(Error::Conflict("approval_work_changed"));}
   let old=sql_query("SELECT * FROM hagency_agent_v1.management_shared_approvals WHERE id=$1").bind::<Text,_>(&input.id).get_result::<Row>(db).await.optional()?;
   if let Some(old)=old {let payload:Value=decode(&old.payload)?;if old.work_id!=w.id || old.owner_user_id!=p.user_id || payload["request"]!=input.request || requester_decides(&payload)!=input.requester_decides{return Err(Error::Conflict("approval_request_changed"));}return Ok(json!({"approval":payload,"digest":old.digest}));}
   if sql_query("SELECT count(*)>=16 AS matched FROM hagency_agent_v1.management_shared_approvals WHERE runtime_id=$1 AND NOT consumed AND expires_at_ms>$2").bind::<Text,_>(&r.id).bind::<BigInt,_>(now).get_result::<Flag>(db).await?.matched {return Err(Error::Unavailable("approval_queue_full"));}
   let expires=(now+input.remaining_ms).min(reserve_lifetime(db,&c.reserve_command,now).await?);
   let mut payload=json!({"id":input.id,"workId":w.id,"agentId":c.reserve_command.proposed_agent_id,"agentName":c.reserve_command.definition.name,"roomId":work.room_id,"eventId":work.event_id,"threadRoot":work.thread_root,"requesterMxid":work.requester_mxid,"ownerMxid":p.mxid,"request":input.request,"expiresAtMs":expires,"sessionScope":match c.runtime {"claude"=>"current_claude_session","octos"=>"current_octos_session","antigravity"=>"current_antigravity_session",_=>"current_codex_session"}});
   if encrypted.is_some(){let m=membership(db,&r).await?;payload["agentMxid"]=json!(m.puppet_mxid);payload["managerMxid"]=json!(c.reserve_command.manager_mxid);}
   if input.requester_decides {payload["deciderMxid"]=json!(work.requester_mxid);}
   let digest=allocation_digest(&payload)?;
   // Other Room members may send the work. Without requester_decides,
   // manager-delegable decisions stay with the manager; with it the sender
   // decides. The column names whoever may read and decide besides the owner.
   let decider=if input.requester_decides {&work.requester_mxid} else {&c.reserve_command.manager_mxid};
   sql_query("INSERT INTO hagency_agent_v1.management_shared_approvals(id,work_id,runtime_id,owner_user_id,requester_mxid,room_id,payload,digest,expires_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)").bind::<Text,_>(&input.id).bind::<Text,_>(&w.id).bind::<Text,_>(&r.id).bind::<Text,_>(&p.user_id).bind::<Text,_>(decider).bind::<Text,_>(&work.room_id).bind::<Text,_>(wire(&payload)?).bind::<Text,_>(&digest).bind::<BigInt,_>(expires).execute(db).await?;
   Ok(json!({"approval":payload,"digest":digest}))
  }).await
    }
    pub(crate) async fn shared_approval_room_page(
        &self,
        p: &Principal,
        input: ApprovalQuery,
        gateway: &Gateway,
    ) -> Result<Value> {
        let after = input.room_allowance_after.clone();
        if let Some(cursor) = after.as_deref().filter(|s| !s.is_empty()) {
            key(cursor)?;
        }
        let room = input.room_id.clone();
        let mut result = self.shared_approvals(p, input).await?;
        result["roomAllowanceSupported"] = json!(true);
        if let (Some(room), Some(after)) = (room, after) {
            // Permission decisions remain available during a Matrix outage.
            if let Ok(Ok(page)) = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                self.room_allowance_page(p, &room, &after, gateway),
            )
            .await
            {
                result["roomAllowancePage"] = page;
            }
        }
        Ok(result)
    }

    /// Records that the reader sent a message of theirs again to some of the
    /// Agents it was sent to, once the copy is sent: the status then offers it
    /// to them no more (`sentAgain`). Recorded only for an Agent the server
    /// kept the message for, as sent by the reader in that room; one record
    /// for each message and Agent, kept with the first copy named, so that
    /// asking again changes nothing. The server cannot check that the copy
    /// exists: a reader can only withdraw offers made to themselves. Answers
    /// the Agents of the request that the reader has such a record for. A
    /// request that would record nothing new is answered from a read alone.
    /// The record is kept without end, as the message's own rows are.
    pub async fn record_shared_sent_again(&self, p: &Principal, input: SentAgain) -> Result<Value> {
        let event = |id: &str| {
            id.starts_with('$')
                && (2..=255).contains(&id.len())
                && !id.chars().any(|c| c.is_control() || c.is_whitespace())
        };
        if input.room_id.len() > 255
            || !input.room_id.starts_with('!')
            || input.room_id.chars().any(char::is_control)
        {
            return Err(Error::Invalid("invalid_room"));
        }
        if !event(&input.event_id)
            || !event(&input.copy_event_id)
            || input.event_id == input.copy_event_id
        {
            return Err(Error::Invalid("invalid_event"));
        }
        let agents = input
            .agents
            .iter()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        if agents.is_empty()
            || agents.len() > 64
            || agents.iter().any(|agent| {
                !agent.starts_with('@')
                    || agent.len() > 255
                    || agent.chars().any(|c| c.is_control() || c.is_whitespace())
            })
        {
            return Err(Error::Invalid("invalid_agents"));
        }
        // The Agents of the request that the message was kept for, in the
        // clear or waiting to be read, as sent by the reader in that room.
        let kept = |set: &str| {
            format!(
                "SELECT DISTINCT mx.puppet_mxid FROM hagency_agent_v1.management_agent_matrix mx \
                 WHERE mx.puppet_mxid=ANY({set}) AND (EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_intake i \
                   WHERE i.assignment_id=mx.assignment_id AND i.event_id=$2 AND i.event_payload::jsonb->>'room_id'=$1 \
                     AND i.event_payload::jsonb->>'sender_mxid'=$3) \
                 OR EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_e2ee_candidates c \
                   WHERE c.assignment_id=mx.assignment_id AND c.event_id=$2 AND c.payload::jsonb->>'room_id'=$1 \
                     AND c.payload::jsonb->>'sender_mxid'=$3))"
            )
        };
        let recorded = async |db: &mut AsyncPgConnection| -> Result<Value> {
            let recorded = sql_query("SELECT agent_mxid AS mxid FROM hagency_agent_v1.management_shared_sent_again WHERE room_id=$1 AND event_id=$2 AND sender_mxid=$3 AND agent_mxid=ANY($4) ORDER BY 1")
                .bind::<Text, _>(&input.room_id)
                .bind::<Text, _>(&input.event_id)
                .bind::<Text, _>(&p.mxid)
                .bind::<Array<Text>, _>(&agents)
                .load::<Agent>(db)
                .await?;
            Ok(json!({"recorded": recorded.into_iter().map(|a| a.mxid).collect::<Vec<_>>()}))
        };
        // A client posts a record again after a restart, for each copy it
        // still knows of: when every Agent it could be recorded for has it,
        // the answer is read, and the domain writer, which renewals of
        // running work wait for, is not taken.
        let answered = self
            .db
            .transaction(async |db: &mut AsyncPgConnection| {
                Self::authorize_identity(db, p, 0).await?;
                let missing = sql_query(format!(
                    "SELECT EXISTS(SELECT 1 FROM ({}) k(mxid) WHERE NOT EXISTS(\
                     SELECT 1 FROM hagency_agent_v1.management_shared_sent_again s \
                     WHERE s.room_id=$1 AND s.event_id=$2 AND s.sender_mxid=$3 AND s.agent_mxid=k.mxid)) AS matched",
                    kept("$4")
                ))
                .bind::<Text, _>(&input.room_id)
                .bind::<Text, _>(&input.event_id)
                .bind::<Text, _>(&p.mxid)
                .bind::<Array<Text>, _>(&agents)
                .get_result::<Flag>(db)
                .await?
                .matched;
                if missing {
                    return Ok(None);
                }
                recorded(db).await.map(Some)
            })
            .await?;
        if let Some(answer) = answered {
            return Ok(answer);
        }
        self.db.write_transaction(async |db: &mut AsyncPgConnection| {
            Self::authorize(db, p, 0).await?;
            let now = clock(db).await?;
            sql_query(format!("INSERT INTO hagency_agent_v1.management_shared_sent_again(room_id,event_id,agent_mxid,sender_mxid,copy_event_id,recorded_at_ms) SELECT $1,$2,k.mxid,$3,$4,$5 FROM ({}) k(mxid) ON CONFLICT DO NOTHING", kept("$6")))
                .bind::<Text, _>(&input.room_id)
                .bind::<Text, _>(&input.event_id)
                .bind::<Text, _>(&p.mxid)
                .bind::<Text, _>(&input.copy_event_id)
                .bind::<BigInt, _>(now)
                .bind::<Array<Text>, _>(&agents)
                .execute(db)
                .await?;
            recorded(db).await
        }).await
    }

    pub async fn shared_approvals(&self, p: &Principal, input: ApprovalQuery) -> Result<Value> {
        if input
            .room_id
            .as_ref()
            .is_some_and(|s| s.len() > 255 || !s.starts_with('!'))
        {
            return Err(Error::Invalid("invalid_room"));
        }
        if input.execution_thread.as_deref().is_some_and(|id| {
            input.room_id.is_none()
                || !id.starts_with('$')
                || id.len() < 2
                || id.len() > 255
                || id.chars().any(char::is_control)
        }) {
            return Err(Error::Invalid("invalid_execution_thread"));
        }
        self.db.transaction(async |db| {
            let now = clock(db).await?;
            // A request its sender decides is not listed for the owner.
            let rows=sql_query("SELECT * FROM hagency_agent_v1.management_shared_approvals WHERE (requester_mxid=$2 OR (owner_user_id=$1 AND payload::jsonb->'deciderMxid' IS NULL)) AND ($3::text IS NULL OR room_id=$3) AND NOT consumed AND expires_at_ms>$4 ORDER BY expires_at_ms,id LIMIT 16").bind::<Text,_>(&p.user_id).bind::<Text,_>(&p.mxid).bind::<Nullable<Text>,_>(&input.room_id).bind::<BigInt,_>(now).load::<Row>(db).await?;
            let mut result = Vec::new();
            for a in rows {
                if live_request(db, &a, &self.server, now).await? {
                    let payload: Value = decode(&a.payload)?;
                    if !may_read(&a, &payload, p) {
                        continue;
                    }
                    let can = may_decide(&a, &payload, p);
                    result.push(json!({"approval":payload,"digest":a.digest,"decision":a.decision,"canDecide":can}));
                }
            }
            let executions = chat_status::query(db, p, input.room_id.as_deref(), input.execution_thread.as_deref(), now, &self.server).await?;
            Ok(json!({"approvals":result,"executions":executions,"executionThreadFilter":true}))
        }).await
    }
    pub async fn shared_approval(&self, p: &Principal, id: &str) -> Result<Value> {
        key(id)?;
        self.db.read_transaction(async |db| {
            let a = row(db, id, false).await?;
            let payload: Value = decode(&a.payload)?;
            if !may_read(&a, &payload, p) {
                return Err(Error::Unauthorized("approval_reader_required"));
            }
            let now = clock(db).await?;
            if !live_request(db, &a, &self.server, now).await? {
                return Err(Error::Conflict("approval_expired"));
            }
            let can = may_decide(&a, &payload, p);
            Ok(json!({"approval":payload,"digest":a.digest,"decision":a.decision,"canDecide":can}))
        }).await
    }
    pub async fn decide_shared_approval(
        &self,
        p: &Principal,
        input: DecideApproval,
    ) -> Result<Value> {
        key(&input.id)?;
        if !matches!(
            input.decision.as_str(),
            "approve_once" | "approve_session" | "deny"
        ) {
            return Err(Error::Invalid("invalid_permission_decision"));
        }
        self.db.write_transaction(async|db:&mut AsyncPgConnection|{
   let a=row(db, &input.id, true).await?;
   let reviewed:Value=decode(&a.payload)?;
   if !may_decide(&a,&reviewed,p) {return Err(Error::Unauthorized(if requester_decides(&reviewed) {"approval_requester_required"} else {"resource_owner_required"}));}
   if a.digest!=input.digest {return Err(Error::Conflict("approval_request_changed"));}
   let payload:Value=decode(&a.payload)?;
   if input.decision=="approve_session" && payload["request"]["sessionAllowed"]!=true {return Err(Error::Invalid("session_approval_unavailable"));}
   if let Some(decision)=&a.decision {if decision==&input.decision {return Ok(json!({"decision":decision}));}return Err(Error::Conflict("approval_already_decided"));}
   let now=clock(db).await?;if !live_request(db,&a,&self.server,now).await? {return Err(Error::Conflict("approval_expired"));}
   sql_query("UPDATE hagency_agent_v1.management_shared_approvals SET decision=$2,decision_by_owner=$3,decided_by_mxid=$4,decided_at_ms=$5 WHERE id=$1").bind::<Text,_>(&a.id).bind::<Text,_>(&input.decision).bind::<Bool,_>(a.owner_user_id==p.user_id).bind::<Text,_>(&p.mxid).bind::<BigInt,_>(now).execute(db).await?;
   Ok(json!({"decision":input.decision}))
  }).await
    }
    pub async fn take_shared_approval(&self, p: &Principal, input: TakeApproval) -> Result<Value> {
        key(&input.id)?;
        let checked = async |db: &mut AsyncPgConnection, lock| {
            let a = row(db, &input.id, lock).await?;
            let r = runtime(db, &a.runtime_id).await?;
            let now = clock(db).await?;
            require_activity(db, p, &r, &input.authority, &self.server, now).await?;
            if a.digest != input.digest || a.owner_user_id != p.user_id {
                return Err(Error::Unauthorized("approval_request_changed"));
            }
            if !live_request(db, &a, &self.server, now).await? {
                return Err(Error::Conflict("approval_expired"));
            }
            Ok(a)
        };
        let mut a = self
            .db
            .read_transaction(async |db| checked(db, false).await)
            .await?;
        if a.decision.is_some() {
            a = self.db.write_transaction(async |db| {
                let a = checked(db, true).await?;
                sql_query("UPDATE hagency_agent_v1.management_shared_approvals SET consumed=true WHERE id=$1 AND decision IS NOT NULL AND NOT consumed")
                    .bind::<Text,_>(&a.id).execute(db).await?;
                Ok(a)
            }).await?;
        }
        Ok(
            json!({"id":a.id,"digest":a.digest,"decision":a.decision,"ownerApproved":a.decision_by_owner,"decidedByMxid":a.decided_by_mxid}),
        )
    }
}

#[cfg(test)]
mod claude_tests {
    use super::*;
    #[test]
    fn shared_claude_permission_rejects_delegation_questions_and_open_schema() {
        let request = json!({"id":"native-request","method":"claude/can_use_tool","params":{"sessionId":"native-session","toolName":"Bash","input":{"command":"ls"}},"sessionAllowed":false,"managerCanDecide":false});
        assert_eq!(plain_request_runtime(&request, false).unwrap(), "claude");
        // A request the sender decides says so, and only then.
        assert!(plain_request_runtime(&request, true).is_err());
        let mut delegated = request.clone();
        delegated["managerCanDecide"] = json!(true);
        assert_eq!(plain_request_runtime(&delegated, true).unwrap(), "claude");
        assert!(plain_request_runtime(&delegated, false).is_err());
        for (pointer, value) in [
            ("/sessionAllowed", json!(true)),
            ("/managerCanDecide", json!(true)),
            ("/id", json!(7)),
            ("/method", json!("request_user_input")),
            ("/params/sessionId", json!("")),
            ("/params/toolName", json!("bad\nname")),
            ("/params/input", json!("ls")),
        ] {
            let mut wrong = request.clone();
            *wrong.pointer_mut(pointer).unwrap() = value;
            assert!(plain_request_runtime(&wrong, false).is_err(), "{pointer}");
        }
        let mut wrong = request.clone();
        wrong["managerOverride"] = json!(true);
        assert!(plain_request_runtime(&wrong, false).is_err());
        let mut wrong = request;
        wrong["params"]["threadId"] = json!("codex-thread");
        assert!(plain_request_runtime(&wrong, false).is_err());
    }
    fn principal(user_id: &str, mxid: &str) -> Principal {
        Principal {
            user_id: user_id.into(),
            mxid: mxid.into(),
            subject: String::new(),
            session_id: String::new(),
            client_id: String::new(),
            valid_until_ms: 0,
            device_id: None,
            device_generation: None,
        }
    }
    fn approval(column: &str) -> Row {
        Row {
            id: "sap_1".into(),
            work_id: "work".into(),
            runtime_id: "runtime".into(),
            owner_user_id: "owner".into(),
            requester_mxid: column.into(),
            payload: String::new(),
            digest: String::new(),
            expires_at_ms: 0,
            decision: None,
            decision_by_owner: None,
            consumed: false,
            decided_by_mxid: None,
        }
    }
    #[test]
    fn a_request_its_sender_decides_is_hidden_from_the_owner_and_the_manager() {
        let owner = principal("owner", "@owner:test");
        let manager = principal("manager", "@manager:test");
        let sender = principal("sender", "@sender:test");
        // The sender decides: only the sender reads or decides it.
        let row = approval("@sender:test");
        let payload = json!({"deciderMxid":"@sender:test","request":{"managerCanDecide":true}});
        assert!(may_read(&row, &payload, &sender) && may_decide(&row, &payload, &sender));
        for other in [&owner, &manager] {
            assert!(!may_read(&row, &payload, other) && !may_decide(&row, &payload, other));
        }
        // A decider row that is not delegable is decided by nobody.
        let closed = json!({"deciderMxid":"@sender:test","request":{"managerCanDecide":false}});
        assert!(!may_decide(&row, &closed, &sender));
        // The column and the payload must name the same person.
        let moved = approval("@manager:test");
        assert!(!may_read(&moved, &payload, &sender) && !may_read(&moved, &payload, &manager));
        // Requests from older daemons keep the owner's and the manager's roles.
        let old = approval("@manager:test");
        let delegable = json!({"request":{"managerCanDecide":true}});
        let owner_only = json!({"request":{"managerCanDecide":false}});
        assert!(may_decide(&old, &delegable, &owner) && may_decide(&old, &delegable, &manager));
        assert!(may_decide(&old, &owner_only, &owner) && !may_decide(&old, &owner_only, &manager));
        assert!(may_read(&old, &owner_only, &manager) && !may_read(&old, &owner_only, &sender));
    }
    #[test]
    fn shared_octos_permission_uses_a_closed_schema_the_sender_may_decide() {
        let request = json!({"id":"approval-1","method":"octos/can_use_tool",
            "params":{"sessionId":"session-1","toolName":"shell","input":{"body":"synthetic command"}},
            "sessionAllowed":false,"managerCanDecide":false});
        assert_eq!(plain_request_runtime(&request, false).unwrap(), "octos");
        // As for Claude, a request the sender decides says so, and only then.
        assert!(plain_request_runtime(&request, true).is_err());
        let mut delegated = request.clone();
        delegated["managerCanDecide"] = json!(true);
        assert_eq!(plain_request_runtime(&delegated, true).unwrap(), "octos");
        assert!(plain_request_runtime(&delegated, false).is_err());
        let mut session = delegated.clone();
        session["sessionAllowed"] = json!(true);
        assert!(plain_request_runtime(&session, true).is_err());
        for (pointer, value) in [
            ("/sessionAllowed", json!(true)),
            ("/managerCanDecide", json!(true)),
            ("/params/input", json!("command")),
            ("/params/toolName", json!("")),
        ] {
            let mut wrong = request.clone();
            *wrong.pointer_mut(pointer).unwrap() = value;
            assert!(plain_request_runtime(&wrong, false).is_err(), "{pointer}");
        }
        let mut wrong = request;
        wrong["params"]["extra"] = json!(true);
        assert!(plain_request_runtime(&wrong, false).is_err());
    }
    #[test]
    fn shared_antigravity_permission_uses_a_closed_schema_the_sender_may_decide() {
        let request = json!({"id":"approval-1","method":"antigravity/can_use_tool",
            "params":{"sessionId":"session-1","toolName":"run_command","input":{"CommandLine":"ls"}},
            "sessionAllowed":false,"managerCanDecide":false});
        assert_eq!(
            plain_request_runtime(&request, false).unwrap(),
            "antigravity"
        );
        assert!(plain_request_runtime(&request, true).is_err());
        let mut delegated = request.clone();
        delegated["managerCanDecide"] = json!(true);
        assert_eq!(
            plain_request_runtime(&delegated, true).unwrap(),
            "antigravity"
        );
        assert!(plain_request_runtime(&delegated, false).is_err());
        let mut session = delegated;
        session["sessionAllowed"] = json!(true);
        assert!(plain_request_runtime(&session, true).is_err());
    }
}
