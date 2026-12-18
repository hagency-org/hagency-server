//! Saved thread context and delivery evidence; never a substitute for live work authority.
use super::*;
use crate::management_allocation_types::allocation_encoding;
use crate::management_shared_context_types::*;

#[derive(QueryableByName)]
struct ContextRow {
    #[diesel(sql_type=Text)]
    payload: String,
    #[diesel(sql_type=Text)]
    digest: String,
    #[diesel(sql_type=Text)]
    input_digest: String,
}
#[derive(QueryableByName)]
struct DeliveryRow {
    #[diesel(sql_type=Text)]
    payload: String,
    #[diesel(sql_type=Text)]
    digest: String,
    #[diesel(sql_type=Text)]
    matrix_content: String,
}
#[derive(QueryableByName)]
struct Outbound {
    #[diesel(sql_type=Text)]
    content: String,
    #[diesel(sql_type=Text)]
    content_digest: String,
    #[diesel(sql_type=Text)]
    matrix_txn_id: String,
    #[diesel(sql_type=Text)]
    state: String,
    #[diesel(sql_type=Nullable<Text>)]
    matrix_event_id: Option<String>,
    #[diesel(sql_type=Nullable<BigInt>)]
    sent_at_ms: Option<i64>,
}
#[derive(QueryableByName)]
struct Number {
    #[diesel(sql_type=BigInt)]
    count: i64,
}

pub(in super::super) async fn register_mode(
    db: &mut AsyncPgConnection,
    _policy: &ManagementPolicy,
    id: &str,
) -> Result<()> {
    let encrypted=sql_query("SELECT coalesce((payload::jsonb->>'encrypted')::boolean,false) AS matched FROM hagency_agent_v1.management_shared_work WHERE id=$1").bind::<Text,_>(id).get_result::<Flag>(db).await?.matched;
    sql_query("INSERT INTO hagency_agent_v1.management_shared_input_modes VALUES($1,$2)")
        .bind::<Text, _>(id)
        .bind::<Text, _>(if !encrypted {
            "thread_context_v1"
        } else {
            "plain_text_v1"
        })
        .execute(db)
        .await?;
    Ok(())
}
async fn mode(db: &mut AsyncPgConnection, id: &str) -> Result<String> {
    Ok(sql_query("SELECT mode AS payload FROM hagency_agent_v1.management_shared_input_modes WHERE work_id=$1")
        .bind::<Text,_>(id).get_result::<Json>(db).await.optional()?.ok_or(Error::Conflict("shared_work_input_mode_missing"))?.payload)
}
pub(super) async fn require_plain(db: &mut AsyncPgConnection, id: &str) -> Result<()> {
    let encrypted = sql_query("SELECT coalesce((payload::jsonb->>'encrypted')::boolean,false) AS matched FROM hagency_agent_v1.management_shared_work WHERE id=$1")
        .bind::<Text,_>(id).get_result::<Flag>(db).await?.matched;
    if !encrypted || mode(db, id).await? != "plain_text_v1" {
        return Err(Error::Conflict("shared_work_context_required"));
    }
    Ok(())
}
fn fresh(policy: &ManagementPolicy) -> Result<()> {
    if !policy.shared_thread_context() {
        return Err(Error::Unavailable(
            "shared_thread_context_issuance_unavailable",
        ));
    }
    Ok(())
}
async fn owned(
    db: &mut AsyncPgConnection,
    p: &Principal,
    id: &str,
    input: &SharedWorkEvidenceInput,
    server: &str,
) -> Result<(WorkRow, Runtime, SharedWorkItem)> {
    DomainStore::authorize(db, p, 0).await?;
    key(id)?;
    let w = work_row(db, id).await?;
    let r = runtime(db, &w.runtime_id).await?;
    owner(&original(db, &r).await?, p)?;
    command(&r, server)?;
    if w.digest != input.work_digest || r.digest != input.runtime_command_digest {
        return Err(Error::Conflict("shared_work_changed"));
    }
    let item = item(&w, &r)?;
    Ok((w, r, item))
}
async fn saved_context(
    db: &mut AsyncPgConnection,
    w: &SharedWorkItem,
) -> Result<Option<SharedContextRecord>> {
    let row=sql_query("SELECT payload,digest,input_digest FROM hagency_agent_v1.management_shared_contexts WHERE work_id=$1")
        .bind::<Text,_>(&w.id).get_result::<ContextRow>(db).await.optional()?;
    let Some(row) = row else { return Ok(None) };
    let c: SharedThreadContext = decode(&row.payload)?;
    if allocation_digest(&c)? != row.digest || hash(&render_context(&c, w)?) != row.input_digest {
        return Err(Error::Conflict("shared_context_changed"));
    }
    Ok(Some(SharedContextRecord {
        context: c,
        context_digest: row.digest,
        input_digest: row.input_digest,
    }))
}
pub(super) async fn native_input(db: &mut AsyncPgConnection, w: &SharedWorkItem) -> Result<bool> {
    Ok(mode(db, &w.id).await? == "thread_context_v1"
        && saved_context(db, w)
            .await?
            .is_some_and(|c| c.context.version == 3))
}
pub(super) async fn saved_input_digest(
    db: &mut AsyncPgConnection,
    w: &SharedWorkItem,
) -> Result<String> {
    if mode(db, &w.id).await? == "plain_text_v1" {
        return Ok(w.body_digest.clone());
    }
    Ok(saved_context(db, w)
        .await?
        .ok_or(Error::Conflict("shared_context_required"))?
        .input_digest)
}
fn delivery_matches(d: &SharedReplyDelivery, w: &SharedWorkItem, content: &str) -> Result<()> {
    d.validate()?;
    let value: Value = decode(content)?;
    if d.work_id != w.id
        || d.work_digest != allocation_digest(w)?
        || d.assignment_id != w.assignment_id
        || d.runtime_command_digest != w.runtime_command_digest
        || d.room_id != w.room_id
        || d.thread_root != w.thread_root
        || d.source_event_id != w.event_id
        || hash(content) != d.matrix_content_digest
        // A rendering change cannot invalidate immutable delivery evidence.
        // Compare the exact closed content described by the receipt, including
        // its original optional HTML, while retaining the original byte hash.
        || value != d.content()
    {
        return Err(Error::Conflict("shared_reply_delivery_changed"));
    }
    Ok(())
}

async fn delivery(
    db: &mut AsyncPgConnection,
    w: &SharedWorkItem,
) -> Result<SharedReplyObservation> {
    let old=sql_query("SELECT payload,digest,matrix_content FROM hagency_agent_v1.management_shared_reply_deliveries WHERE work_id=$1")
        .bind::<Text,_>(&w.id).get_result::<DeliveryRow>(db).await.optional()?;
    if let Some(old) = old {
        let receipt: SharedReplyDelivery = decode(&old.payload)?;
        delivery_matches(&receipt, w, &old.matrix_content)?;
        if allocation_digest(&receipt)? != old.digest {
            return Err(Error::Conflict("shared_reply_delivery_changed"));
        }
        return Ok(SharedReplyObservation {
            state: Some("sent".into()),
            delivery: Some(SharedDeliveryRecord {
                receipt,
                receipt_digest: old.digest,
            }),
        });
    }
    let out=sql_query("SELECT content,content_digest,matrix_txn_id,state,matrix_event_id,sent_at_ms FROM hagency_agent_v1.management_shared_replies WHERE work_id=$1")
        .bind::<Text,_>(&w.id).get_result::<Outbound>(db).await.optional()?;
    let Some(out) = out else {
        return Ok(SharedReplyObservation {
            state: None,
            delivery: None,
        });
    };
    if out.state != "sent" {
        return Ok(SharedReplyObservation {
            state: Some(out.state),
            delivery: None,
        });
    }
    let value: Value = decode(&out.content)?;
    let body = value["body"]
        .as_str()
        .ok_or(Error::Conflict("shared_reply_delivery_changed"))?
        .to_string();
    let receipt = SharedReplyDelivery {
        version: 1,
        work_id: w.id.clone(),
        work_digest: allocation_digest(w)?,
        assignment_id: w.assignment_id.clone(),
        runtime_command_digest: w.runtime_command_digest.clone(),
        room_id: w.room_id.clone(),
        thread_root: w.thread_root.clone(),
        source_event_id: w.event_id.clone(),
        matrix_txn_id: out.matrix_txn_id,
        matrix_event_id: out
            .matrix_event_id
            .ok_or(Error::Conflict("shared_reply_delivery_missing"))?,
        matrix_content_digest: out.content_digest,
        body_digest: hash(&body),
        body,
        formatted_body: value
            .get("formatted_body")
            .and_then(Value::as_str)
            .map(str::to_owned),
        sent_at_ms: out
            .sent_at_ms
            .ok_or(Error::Conflict("shared_reply_delivery_missing"))?,
    };
    delivery_matches(&receipt, w, &out.content)?;
    let digest = allocation_digest(&receipt)?;
    sql_query(
        "INSERT INTO hagency_agent_v1.management_shared_reply_deliveries VALUES($1,$2,$3,$4)",
    )
    .bind::<Text, _>(&w.id)
    .bind::<Text, _>(allocation_encoding(&receipt)?)
    .bind::<Text, _>(&digest)
    .bind::<Text, _>(&out.content)
    .execute(db)
    .await?;
    Ok(SharedReplyObservation {
        state: Some("sent".into()),
        delivery: Some(SharedDeliveryRecord {
            receipt,
            receipt_digest: digest,
        }),
    })
}
async fn freeze(db: &mut AsyncPgConnection, w: &SharedWorkItem) -> Result<SharedContextRecord> {
    if let Some(saved) = saved_context(db, w).await? {
        return Ok(saved);
    }
    let ordinal=sql_query("INSERT INTO hagency_agent_v1.management_shared_context_sequences VALUES($1,$2,$3,1) ON CONFLICT(assignment_id,room_id,thread_root) DO UPDATE SET ordinal=hagency_agent_v1.management_shared_context_sequences.ordinal+1 RETURNING ordinal AS count")
        .bind::<Text,_>(&w.assignment_id).bind::<Text,_>(&w.room_id).bind::<Text,_>(&w.thread_root).get_result::<Number>(db).await?.count;
    let binding = sql_query(
        "SELECT demand_id AS id FROM hagency_agent_v1.management_shared_demand_bindings WHERE work_id=$1 UNION ALL SELECT demand_id AS id FROM hagency_agent_v1.management_shared_budget_demand_bindings WHERE work_id=$1",
    )
    .bind::<Text, _>(&w.id)
    .get_result::<Id>(db)
    .await
    .optional()?;
    let (demand_binding_digest, control_revision) = if let Some(binding) = binding {
        let b = if let Some(b) = demands::binding(db, &binding.id).await? {
            Some(b)
        } else {
            demands::budget::binding(db, &binding.id).await?
        }
        .ok_or(Error::Conflict("shared_context_binding_changed"))?;
        if b.work_id != w.id
            || b.work_digest != allocation_digest(w)?
            || b.assignment_id != w.assignment_id
            || b.runtime_command_digest != w.runtime_command_digest
            || b.event_id != w.event_id
            || b.received_at_ms != w.created_at_ms
        {
            return Err(Error::Conflict("shared_context_binding_changed"));
        }
        (Some(allocation_digest(&b)?), Some(b.control_revision))
    } else {
        (None, None)
    };
    // Version 1 pages one past its cap to learn whether anything was omitted.
    let c = SharedThreadContext {
        version: 3,
        input_profile: INPUT_PROFILE_V3.into(),
        work_id: w.id.clone(),
        work_digest: allocation_digest(w)?,
        assignment_id: w.assignment_id.clone(),
        runtime_command_digest: w.runtime_command_digest.clone(),
        demand_binding_digest,
        control_revision,
        room_id: w.room_id.clone(),
        thread_root: w.thread_root.clone(),
        event_id: w.event_id.clone(),
        received_at_ms: w.created_at_ms,
        context_ordinal: ordinal,
        coverage: COVERAGE_NATIVE_HISTORY.into(),
        omitted_earlier: true,
        history: vec![],
    };
    let input_digest = hash(&render_context(&c, w)?);
    let digest = allocation_digest(&c)?;
    sql_query(
        "INSERT INTO hagency_agent_v1.management_shared_contexts VALUES($1,$2,$3,$4,$5,$6,$7,$8)",
    )
    .bind::<Text, _>(&w.id)
    .bind::<Text, _>(&w.assignment_id)
    .bind::<Text, _>(&w.room_id)
    .bind::<Text, _>(&w.thread_root)
    .bind::<BigInt, _>(ordinal)
    .bind::<Text, _>(allocation_encoding(&c)?)
    .bind::<Text, _>(&digest)
    .bind::<Text, _>(&input_digest)
    .execute(db)
    .await?;
    Ok(SharedContextRecord {
        context: c,
        context_digest: digest,
        input_digest,
    })
}
impl DomainStore {
    /// Descriptive preflight, before a native call hold or start. Policy-off reads remain
    /// available.
    pub async fn shared_work_input_mode(
        &self,
        p: &Principal,
        id: &str,
        input: SharedWorkEvidenceInput,
    ) -> Result<SharedWorkInputMode> {
        self.shared_work_input_mode_with_protocol(p, id, input, WorkProtocol::Assignment)
            .await
    }
    pub async fn shared_budget_work_input_mode(
        &self,
        p: &Principal,
        id: &str,
        input: SharedWorkEvidenceInput,
    ) -> Result<SharedWorkInputMode> {
        self.shared_work_input_mode_with_protocol(p, id, input, WorkProtocol::Budget)
            .await
    }
    async fn shared_work_input_mode_with_protocol(
        &self,
        p: &Principal,
        id: &str,
        input: SharedWorkEvidenceInput,
        protocol: WorkProtocol,
    ) -> Result<SharedWorkInputMode> {
        self.db
            .write_transaction(async |db: &mut AsyncPgConnection| {
                let (_, r, w) = owned(db, p, id, &input, &self.server).await?;
                protocol.check(&r)?;
                let mode = mode(db, id).await?;
                let saved = saved_context(db, &w).await?;
                Ok(SharedWorkInputMode {
                    mode,
                    context_digest: saved.as_ref().map(|s| s.context_digest.clone()),
                    input_digest: saved.map(|s| s.input_digest),
                })
            })
            .await
    }
    pub async fn observe_shared_reply(
        &self,
        p: &Principal,
        id: &str,
        input: SharedWorkEvidenceInput,
    ) -> Result<SharedReplyObservation> {
        self.db
            .write_transaction(async |db: &mut AsyncPgConnection| {
                let (_, _, w) = owned(db, p, id, &input, &self.server).await?;
                delivery(db, &w).await
            })
            .await
    }
    pub async fn recover_shared_context(
        &self,
        p: &Principal,
        id: &str,
        input: SharedContextRecoverInput,
    ) -> Result<SharedContextRecord> {
        self.db
            .write_transaction(async |db: &mut AsyncPgConnection| {
                let (_, _, w) = owned(
                    db,
                    p,
                    id,
                    &SharedWorkEvidenceInput {
                        work_digest: input.work_digest,
                        runtime_command_digest: input.runtime_command_digest,
                    },
                    &self.server,
                )
                .await?;
                let saved = saved_context(db, &w)
                    .await?
                    .ok_or(Error::NotFound("shared_context_missing"))?;
                if saved.context_digest != input.context_digest {
                    return Err(Error::Conflict("shared_context_changed"));
                }
                Ok(saved)
            })
            .await
    }
    pub async fn freeze_shared_context(
        &self,
        p: &Principal,
        policy: &ManagementPolicy,
        id: &str,
        input: SharedContextInput,
        gateway: &Gateway,
    ) -> Result<SharedContextRecord> {
        self.freeze_shared_context_with_protocol(
            p,
            policy,
            id,
            input,
            gateway,
            WorkProtocol::Assignment,
        )
        .await
    }
    pub async fn freeze_shared_budget_context(
        &self,
        p: &Principal,
        policy: &ManagementPolicy,
        id: &str,
        input: SharedContextInput,
        gateway: &Gateway,
    ) -> Result<SharedContextRecord> {
        self.freeze_shared_context_with_protocol(
            p,
            policy,
            id,
            input,
            gateway,
            WorkProtocol::Budget,
        )
        .await
    }
    async fn freeze_shared_context_with_protocol(
        &self,
        p: &Principal,
        policy: &ManagementPolicy,
        id: &str,
        input: SharedContextInput,
        gateway: &Gateway,
        protocol: WorkProtocol,
    ) -> Result<SharedContextRecord> {
        if input.version != 3 {
            return Err(Error::Invalid("native_context_protocol_required"));
        }
        key(id)?;
        fresh(policy)?;
        let observed = self
            .shared_work_facts(p, policy, &input.authority, gateway, protocol, Some(id))
            .await?;
        self.db
            .write_transaction(async |db: &mut AsyncPgConnection| {
                Self::authorize(db, p, 0).await?;
                let r = runtime(db, &input.authority.runtime_command_id).await?;
                protocol.check(&r)?;
                require_budget_head(db, &r, &self.server).await?;
                let now = clock(db).await?;
                if !runtime_issuing(db, policy, &r).await? {
                    return Err(Error::Unavailable("shared_execution_issuance_unavailable"));
                }
                worker_protocol::require(db, p, now).await?;
                require_activity(db, p, &r, &input.authority, &self.server, now).await?;
                let row = work_row(db, id).await?;
                let w = item(&row, &r)?;
                facts(&work_membership(db, &r, &w).await?, &observed)?;
                if row.digest != input.work_digest || mode(db, id).await? != "thread_context_v1" {
                    return Err(Error::Conflict("shared_context_binding_changed"));
                }
                if !matches!(row.state.as_str(), "queued" | "acknowledged")
                    && saved_context(db, &w).await?.is_none()
                {
                    return Err(Error::Conflict("shared_context_missing_before_start"));
                }
                freeze(db, &w).await
            })
            .await
    }
    pub async fn start_shared_context_work(
        &self,
        p: &Principal,
        policy: &ManagementPolicy,
        id: &str,
        input: SharedContextStartInput,
        gateway: &Gateway,
    ) -> Result<SharedContextStart> {
        self.start_shared_context_work_with_protocol(
            p,
            policy,
            id,
            input,
            gateway,
            WorkProtocol::Assignment,
        )
        .await
    }
    pub async fn start_shared_budget_context_work(
        &self,
        p: &Principal,
        policy: &ManagementPolicy,
        id: &str,
        input: SharedContextStartInput,
        gateway: &Gateway,
    ) -> Result<SharedContextStart> {
        self.start_shared_context_work_with_protocol(
            p,
            policy,
            id,
            input,
            gateway,
            WorkProtocol::Budget,
        )
        .await
    }
    async fn start_shared_context_work_with_protocol(
        &self,
        p: &Principal,
        policy: &ManagementPolicy,
        id: &str,
        input: SharedContextStartInput,
        gateway: &Gateway,
        protocol: WorkProtocol,
    ) -> Result<SharedContextStart> {
        key(id)?;
        fresh(policy)?;
        let observed = self
            .shared_work_facts(p, policy, &input.authority, gateway, protocol, Some(id))
            .await?;
        self.db.write_transaction(async|db:&mut AsyncPgConnection|{

            Self::authorize(db,p,0).await?;let r=runtime(db,&input.authority.runtime_command_id).await?;protocol.check(&r)?;require_budget_head(db,&r,&self.server).await?;let now=clock(db).await?;
            if !runtime_issuing(db,policy,&r).await?{return Err(Error::Unavailable("shared_execution_issuance_unavailable"));}
            worker_protocol::require(db,p,now).await?;let original=require_activity(db,p,&r,&input.authority,&self.server,now).await?;
            // As on the plain route: work whose message has ended is given up
            // first, and its start refused below, and work from before the
            // turn of the Agent's period is refused.
            let scope=command(&r,&self.server)?;
            let lapsed=super::lapse_unbegun(db,&r.id,now,super::period_start(&scope,now)?).await?;
            super::kept(lapsed,async{
            let row=work_row(db,id).await?;let w=item(&row,&r)?;facts(&work_membership(db,&r,&w).await?,&observed)?;
            if row.digest!=input.work_digest || mode(db,id).await?!="thread_context_v1" {return Err(Error::Conflict("shared_context_binding_changed"));}
            if let Some(calendar)=scope.reserve_command.pool_grant.as_ref().and_then(|g|g.calendar.as_ref()) {
                let period=calendar.period_at(now as u64).map_err(|_|Error::Conflict("agent_period_changed"))?;
                if w.created_at_ms<period.start_ms as i64 || w.created_at_ms>=period.end_ms as i64 {return Err(Error::Conflict("agent_period_changed"));}
            }
            refusals::ensure_unfenced(db,id).await?;let saved=saved_context(db,&w).await?.ok_or(Error::Conflict("shared_context_required"))?;
            if saved.context_digest!=input.context_digest || saved.input_digest!=input.input_digest {return Err(Error::Conflict("shared_context_changed"));}
            if row.started_at_ms.is_none() && super::budget_retired(db,protocol,&r).await? {return Err(Error::Conflict("shared_work_definitively_not_started"));}
            if row.state=="queued" {return Err(Error::Conflict("shared_work_not_acknowledged"));}
            let newly=row.state=="acknowledged";
            if newly {
                let busy=sql_query("SELECT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_work WHERE runtime_id=$1 AND (state IN('started','unknown') OR (started_at_ms IS NOT NULL AND NOT usage_complete))) AS matched").bind::<Text,_>(&r.id).get_result::<Flag>(db).await?.matched;
                if busy{return Err(Error::Conflict("shared_work_unsettled"));}
                let known=match Box::pin(super::super::periods::current_known(db,&original.reserve_command.request_id,now)).await? {
                    Some(known)=>known,
                    None=>sql_query("SELECT LEAST(coalesce(sum(w.known_consumed_tokens),0),9007199254740992)::bigint AS now FROM hagency_agent_v1.management_shared_work w JOIN hagency_agent_v1.management_shared_runtimes r ON r.id=w.runtime_id WHERE r.assignment_id=$1").bind::<Text,_>(&w.assignment_id).get_result::<Clock>(db).await?.now,
                };
                let exhausted=known>=original.execution_budget.as_ref().map_or(original.reserve_command.requested_tokens,|b|b.effective_ceiling_tokens);
                if exhausted{return Err(Error::Conflict("shared_budget_exhausted"));}
                sql_query("INSERT INTO hagency_agent_v1.management_shared_context_starts VALUES($1,$2,$3,$4)").bind::<Text,_>(id).bind::<Text,_>(&saved.context_digest).bind::<Text,_>(&saved.input_digest).bind::<BigInt,_>(input.authority.epoch).execute(db).await?;
                sql_query("UPDATE hagency_agent_v1.management_shared_work SET state='started',started_at_ms=$2,start_epoch=$3 WHERE id=$1").bind::<Text,_>(id).bind::<BigInt,_>(now).bind::<BigInt,_>(input.authority.epoch).execute(db).await?;
            }else if row.started_at_ms.is_none(){return Err(Error::Conflict("shared_work_not_started"));}
            Ok(SharedContextStart{start:SharedWorkStart{work:w,work_digest:row.digest,activity_epoch:input.authority.epoch,newly_started:newly},context_digest:saved.context_digest,input_digest:saved.input_digest})
            }.await)
        }).await?
    }
}

// Exercise the same freeze/start pair as the current client. Direct plaintext
// start refusal is separately pinned by the context protocol tests.
#[cfg(test)]
impl DomainStore {
    pub(crate) async fn start_current_work(
        &self,
        p: &crate::store::Principal,
        policy: &ManagementPolicy,
        input: SharedWorkInput,
        gateway: &crate::gateway::Gateway,
    ) -> crate::Result<SharedWorkStart> {
        self.start_current_test_work(p, policy, input, gateway, false)
            .await
    }
    pub(crate) async fn start_current_budget_work(
        &self,
        p: &crate::store::Principal,
        policy: &ManagementPolicy,
        input: SharedWorkInput,
        gateway: &crate::gateway::Gateway,
    ) -> crate::Result<SharedWorkStart> {
        self.start_current_test_work(p, policy, input, gateway, true)
            .await
    }
    async fn start_current_test_work(
        &self,
        p: &crate::store::Principal,
        policy: &ManagementPolicy,
        input: SharedWorkInput,
        gateway: &crate::gateway::Gateway,
        budget: bool,
    ) -> crate::Result<SharedWorkStart> {
        use crate::management_shared_context_types::{SharedContextInput, SharedContextStartInput};
        #[derive(QueryableByName)]
        struct Encrypted {
            #[diesel(sql_type=diesel::sql_types::Bool)]
            value: bool,
        }
        let encrypted = {
            self.db.transaction(async |db| {

                Ok(sql_query("SELECT coalesce((payload::jsonb->>'encrypted')::boolean,false) AS value FROM hagency_agent_v1.management_shared_work WHERE id=$1")
                    .bind::<Text,_>(&input.work_id).get_result::<Encrypted>(db).await?.value)
            }).await?
        };
        if encrypted {
            return if budget {
                self.start_shared_budget_work(p, policy, input, gateway)
                    .await
            } else {
                self.start_shared_work(p, policy, input, gateway).await
            };
        }
        let freeze = SharedContextInput {
            authority: input.authority.clone(),
            work_digest: input.work_digest.clone(),
            version: 3,
        };
        let context = if budget {
            self.freeze_shared_budget_context(p, policy, &input.work_id, freeze, gateway)
                .await?
        } else {
            self.freeze_shared_context(p, policy, &input.work_id, freeze, gateway)
                .await?
        };
        let start = SharedContextStartInput {
            authority: input.authority,
            work_digest: input.work_digest,
            context_digest: context.context_digest,
            input_digest: context.input_digest,
        };
        Ok(if budget {
            self.start_shared_budget_context_work(p, policy, &input.work_id, start, gateway)
                .await?
        } else {
            self.start_shared_context_work(p, policy, &input.work_id, start, gateway)
                .await?
        }
        .start)
    }
}

#[cfg(test)]
mod delivery_format_tests {
    use super::*;

    #[test]
    fn shared_context_delivery_preserves_legacy_markdown_and_exact_rich_evidence() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/management-shared-thread-context-v1.json"
        ))
        .unwrap();
        let w: SharedWorkItem = serde_json::from_value(fixture["previousWork"].clone()).unwrap();
        let mut d: SharedReplyDelivery =
            serde_json::from_value(fixture["delivery"].clone()).unwrap();
        d.body = "## Older answer\n\n**Markdown** remains unchanged.".into();
        d.body_digest = hash(&d.body);
        let legacy = serde_json::to_string(&d.content()).unwrap();
        d.matrix_content_digest = hash(&legacy);
        assert_ne!(
            d.content(),
            crate::workers::reply_content(false, &w.room_id, &w.thread_root, &d.body)
        );
        delivery_matches(&d, &w, &legacy).unwrap();
        assert!(
            serde_json::to_value(&d)
                .unwrap()
                .get("formattedBody")
                .is_none()
        );
        let rich = crate::workers::reply_content(false, &w.room_id, &w.thread_root, &d.body);
        d.formatted_body = Some(rich["formatted_body"].as_str().unwrap().into());
        let rich = serde_json::to_string(&rich).unwrap();
        d.matrix_content_digest = hash(&rich);
        delivery_matches(&d, &w, &rich).unwrap();
        let mut changed = d.clone();
        changed.formatted_body.as_mut().unwrap().push('!');
        assert!(delivery_matches(&changed, &w, &rich).is_err());
        for field in ["body", "msgtype", "format", "m.relates_to", "unexpected"] {
            let mut content: Value = serde_json::from_str(&rich).unwrap();
            content[field] = json!("changed");
            let content = serde_json::to_string(&content).unwrap();
            let mut changed = d.clone();
            changed.matrix_content_digest = hash(&content);
            assert!(delivery_matches(&changed, &w, &content).is_err(), "{field}");
        }
    }
}
