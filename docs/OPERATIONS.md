# Hagency Agent ownership and message processing

Pass `--json-logs` to `hagency-server` for one JSON object per log event. The default is text. Both formats use `RUST_LOG` for filtering.

## Resource-pool Agents (schema 24)

Desktop discovers this workflow through `resource-pool-agents-v1`. New Agents use a selected resource pool directly: no project, intermediate project reservation, or Matrix Space is created. Historical projects and immutable receipts remain available for recovery and cleanup; new management project requests are disabled.

1. The resource owner connects the executor, configures a resource, and obtains resource admission. The owner reviews and publishes a native capacity grant naming the Matrix accounts allowed to request Agents.
2. An applicant opens **Hagency → Resource pools**, browses pools from multiple owners, selects an eligible pool, and requests an Agent with a name, instructions, capability, and token ceiling.
3. Desktop creates an independent private Matrix conversation using the applicant's current account and invites the appservice. Room creation and Agent submission have durable command journals; uncertain responses recover the original operation.
4. Only the selected resource owner approves or rejects. Global administrators cannot approve on the owner's behalf. The original device then verifies and reserves capacity in its native ledger; approval alone does not mean a successful hold.
5. The server verifies the conversation and joins the Agent identity; the executor qualifies its runtime. The applicant can view progress, control automatic replies, and use the named conversation.
6. The applicant may remove the Agent; the resource owner may stop supply. Both stop new work and initiate cleanup. Consumed and unresolved usage remains retained until original evidence establishes its disposition.

Each Agent uses one pool. Published capacity is not a live free-balance claim. The former self-project-approval option is absent from new grants.

Validate with isolated accounts/devices/ledgers: two owners' pool visibility, selected-owner-only decisions, exact retries, insufficient balance, first and subsequent work, applicant removal, owner withdrawal, restart recovery, and populated schema upgrades. Do not publish real resource capacity merely to run a test.


[中文](OPERATIONS.zh-CN.md) · [Documentation](README.md)

The current architecture uses the required integrated Appservice, permanent
personal ownership and local execution. Fleet/Hafleet, Engagement, resource
allocation approvals, old native enrollment, authority import and Miniapp aliases
have been removed. Old business structures are neither accepted nor imported.
See the [cutover audit](../crates/agent-service/legacy-cutover.md).

## Component boundaries

| Component | Responsibility |
| --- | --- |
| Palpo | Existing Matrix users, Rooms, Spaces, events, client/federation APIs, Appservices and generic administration |
| Pasion | Personal accounts, OAuth/OIDC, authorization scopes, sessions, registration and administrator roles |
| `crates/agent-service` | New PostgreSQL identities/devices, permanent owner, creation policy, leases, owner events and reply outbox |
| `crates/backend` | One listener/process, required Appservice registration, trusted Matrix gateway/workers, browser auth/BFF |
| `crates/frontend` | Generic Palpo/Pasion administration plus Project/Agent ownership, bindings and creation policy |
| `chrislearn/hagency-client` | Codex execution, Room/user quotas, requester filtering, risky tool decisions and actual usage |

Palpo/Pasion default functionality and their database schemas/migrations remain
owned by those components. Hagency uses `hagency_agent_v1` in its separate database.
The former `hagency_admin_state` document is no longer loaded or migrated.

## Identity and creation rights

Managed projects use one **project manager** role as of management schema 22.
Approval of a project automatically establishes its manager as its project
authority. That same person sets up and verifies the Matrix workspace, requests
agents, confirms their admission and budget increases, and removes agents.
Confirmation remains explicit; no separate project administrator account or
assignment is required. The resource owner also coordinates capacity. Global server administration
retains its admission responsibilities.

Upgrades merge any separate project authority into the existing manager while
retaining the previous authority and immutable command/decision history.
Changed-authority setups require the manager to update their requirements and
verify membership in the original Matrix rooms. Dependent execution is fenced,
and unresolved capacity holds remain until cleanup completes. Legacy API fields
named `administrator` identify the manager; assigning a different person is
rejected. Session discovery advertises `project-manager-authority-v1`.

Management schema 23 automatically makes each resource owner its capacity
coordinator. Resource registration and native capacity review have no separate
coordinator selector. The owner approves project reservations under the existing
grant; the project manager approves agents within that reservation. Owners who
also manage a project remain subject to the grant's explicit self-approval setting.

Upgrades retain original grant receipts, accepted executor commands and usage
history. Current contribution authority and allocation reviewers become the
owner, with previous values retained in an immutable migration audit. Pending
notifications move to that owner. Old delegated receipts remain usable by the
owner without rewriting their digest or resetting capacity. Session discovery
advertises `resource-owner-coordinator-v1`. No separate coordinator account is
needed; legacy wire fields keep their names for saved-command compatibility.

When project reservations are enabled, session discovery advertises
`admission-bound-grants-v2` before the first capacity grant exists. Desktop uses
this capability to review and publish a version 2 native receipt bound to the
contribution's approved `admissionRequestId`. The enrolled owner device must
publish it; a different admission or executor is rejected. A grant cannot be
replaced for the same admission after revocation; exact retries recover the
existing result. Version 1 receipts retain their original serialization and
digests for compatibility. Publishing the first eligible grant creates capacity
approval requests for already-approved projects in the owner's inbox.

Users sign in with their own Matrix account through Pasion Authorization Code +
PKCE. Pasion introspection and real Matrix whoami establish issuer, subject,
client and MXID before granting short server authorization. Device credentials
are bound to a user session, generation, revocation and the real clock. A request
body cannot assert ownership.

An Agent's owner and puppet MXID never change. There is no transfer or ownership
deletion API. Agents are independent of Projects and can bind to multiple
Project/Room pairs, each with separate permission, lifecycle, generation and
routing scope. Local context and budgets must also remain scoped by binding.

Each Project maps to one Matrix Space. Rooms retain independent membership;
Space membership does not imply membership in every child Room. Creation checks
live owner membership in both, the actual Space-child relationship and the
service's invitation capability. Managers register existing Spaces/Rooms;
normal Matrix APIs continue to create discussions and manage their members.

Project policy allows members by default. Deny overrides default and explicit
allow. A Space manager may disable the default and maintain allow/deny lists,
with real Matrix administration checks and revision fencing. Creation denial
does not stop existing Agents. Administrator Project/Room pauses and owner
Agent/binding pauses are separate; the owner cannot bypass an administrator pause.

## Appservice and execution

The integrated Appservice is required. Users and local installations do not
create a separate Fleet or Appservice. A puppet in its reserved namespace needs
a durable permanent owner mapping; querying an unknown reserved name does not
create an ownerless account.

AS transactions are acknowledged after persistence; an offline client does not
block ACK. Trusted workers route canonical plaintext mentions and follow-ups in
registered threads. Fresh owner/requester/Room/Space facts and active
Agent/binding generations are checked for delivery and replies. Conflicting
replays fail and queues are bounded. For encrypted Rooms the executor holds a
Matrix device for the Agent and decrypts messages locally; the server routes
metadata and checks membership and assignment authority. A pooled message that
waits for an executor able to decrypt it is kept for every member Agent of its
room, also one that is stopped, and can run only if it is admitted within 24
hours while its Agent runs as it did when the message arrived; otherwise it
ends as a message in the clear would. Its metadata record is kept for seven
days, so that the room's status can list it as ended and the executor can
still admit it with that end, and only records under 24 hours count toward the
limit of 10,000 waiting records per Agent. Pooled Agents always
use this executor-device design, so the resource provider can access plaintext
and the Agent device token. Revocation prevents future authorized access but
cannot recover keys or plaintext already received. Compatible execution clients
and the management options in [the host example](../config/examples/hagency.toml)
are required. Check for `shared-agent-e2ee-v1` in discovery before creating
an encrypted pool room. The authenticated management session reports the same
host setting in `encryptedDeliveryEnabled`. Pool visibility
alone does not enable encrypted delivery. Each turn still requires a current
executor, room membership, run control, keys and capacity.

Personal Agents also use an executor-held Matrix device. Leave
`personal_encrypted_delivery` unset or set it to `"executor_device"`.

One Agent has one active device execution lease. Epoch, device generation,
session expiry and revocation fence old authority. ACK records durable client
receipt; start and completion are separate states. Replaying the same execution
start must not run the model again. Lost running authority becomes unknown and
is not automatically executed by a replacement device. The server cannot undo
already executed local tools.

Replies enter a durable outbox with a stable Matrix transaction ID and immutable
payload. Unknown sends retain that transaction; no new attempt is invented.
Denied delivery authority prevents automatic sending after rejoining. Evidence
of a completed send must match the actual canonical event, transaction and
payload. Cross-epoch reconciliation of a known result must be explicit; it must
not relax ordinary submit fencing or release unknown usage/side-effect holds.
Availability of that operation depends on the current transport API/tests.

Explicit known-result recovery is implemented at
`/hagency/api/v1/execution/replies/reconcile-known`. Original `dispatchEpoch` stays
fixed; separate `deliveryEpoch` records current send authorization. Sent receipts
retain their original event ID. Pending/unknown retries retain the transaction
and payload; a delivery block cannot be cleared. See the
[transport contract](../crates/agent-service/src/transport-README.md).

## Browser and native APIs

BrowserAuth provides `/hagency/api/login/token`, `/hagency/api/session` and `/hagency/api/logout`, with
live identity/admin rechecks, cookie/CSRF/origin protection and OAuth handover.
It has no old business store.

`/hagency/api/browser/v1` is a closed management BFF. It uses the saved personal
OAuth grant to obtain a separately verified short authorization and revokes it
after the operation. Credentials are never returned to the browser. It allows
Project/Agent/binding operations only, without device execution or an arbitrary
HTTP proxy. Creating an Agent and changing its execution device need a device
credential, so they stay in Hagency Desktop. Native `/hagency/api/v1` continues rejecting browser Cookie/Origin;
it provides Pasion proof, device and execution protocols. AS keeps Matrix AS APIs.

Browser pages are `/hagency/projects` and `/hagency/agents`. Local quotas, model
settings and tool policy are not submitted for server approval. Fleet/resource
approval/account-approval pages and aliases are gone.

## Validation

```sh
just check-agents
just check-agents-postgres
cargo test --locked -p hagency-server --lib browser_auth::tests
cargo clippy --locked -p hagency-server --all-targets -- -D warnings
cargo check --locked -p hagency-frontend --target wasm32-unknown-unknown
```

The PostgreSQL runner creates/removes a dedicated random database rather than
migrating existing business data. See `scripts/test-agent-integration.py` for
real deployment/PKCE/Matrix delivery checks and its actual arguments. Historical
Fleet validation records do not imply current support or compatibility.


Configure how long a verified sign-in is trusted with `authorization_window_ms`: 30 seconds by default, bounded to thirty seconds through two minutes. A session ends at most this long after its last proof, and every Agent execution lease ends with its session, so an owner computer that makes no request for longer than the window loses its Agents until it proves its sign-in again. A longer window is granted only to a client that asks for it with the `x-hagency-authorization-window-v2-ms` request header when it presents its proof; by sending that header a client says that it shares one local session among its calls, so a longer window costs it nothing. The earlier header, `x-hagency-authorization-window-ms`, is still accepted but gives thirty seconds whatever it asks, and when both are sent the second decides; other clients keep thirty seconds too. So a computer that sends only the earlier header runs at thirty seconds even under a longer configured window: Hagency Desktop 0.5.0-rc.19, and also any build that could use a longer window but does not yet send the second header. Such a computer returns to the longer window at its first proof after it sends the second header. The activity lease of a process working on a message follows the window only when its client asks: it is thirty seconds, so such a process loses its lease after twenty to thirty seconds of silence, unless the request that presents the proof also carries `x-hagency-activity-window: session`. A client that sends it takes a lease as long as its window, and the lease then lasts as long as the window that request was granted, which is thirty seconds without the second header. What is offered (a start command, a ticket, a poll hand-out, a challenge) never follows the window: it keeps a fixed thirty seconds and is offered again when missed. The cost of a longer window is that a sign-in disabled or revoked at the identity service stays usable for up to that long; an explicit sign-out or device revocation on this host still takes effect at once. A renewal never shortens a session: after the window is lowered, each session keeps the end it already has and follows the new window from then on, and no Agent is withdrawn by the change. Each such renewal logs `session_renew_kept_end` with how much later the kept end is than the proof's (`kept_beyond_proof_ms`). An activity lease already issued is not cut either: its next renewal ends no sooner than the lease it renews. Agents are withdrawn when a session, device or user is revoked, or when what they were reserved under ends. That holds from migration `2026-11-26-000155` on: a host that has not run it yet withdraws every pool Agent of a computer whose session end becomes smaller, so upgrade before lowering the window, and do not run that migration's down step while pool Agents exist. Diesel reverts the newest migration first, so it reaches the down step of `2026-11-26-000154` only after that one; to undo `000154` alone, run its `down.sql` by hand and delete its row from `public.__diesel_schema_migrations` (`version='20261126000154'`) in the same transaction. It only puts back a CHECK constraint that no later migration reads, and a server that has it applies it again when it next starts. Raise the window above thirty seconds only on a server that grants it through the second header alone: an earlier server grants it through the earlier header too, so to Hagency Desktop 0.5.0-rc.19, which makes one local session per call and then refuses its own calls. For the same reason, while a computer may run that release, lower the window to thirty seconds before moving the server back to a binary from before the second header. Behind a proxy that drops the date, a server from before server #126, which does not put its time in the body of its answers (`observedAtMs`), leaves every computer that renews while its session keeps an end longer than the window the server now grants, not only one that restarts or wakes, without a sign-in proof from about thirty seconds after that renewal until an answer carries the server's time, or until the computer sleeps or restarts once that end has passed, however long it keeps running: its own Agents stop as not authorized, pooled turns that are running lose their leases and are fenced for good, and nothing new starts. So after lowering the window, wait one old window before moving the server back to a binary from before #126, and behind such a proxy lower the window of such a server only while no computer of an owner it serves hosts Agents. The linked document gives the order and the way back. Every time limit and what it is derived from is listed in [Time limits of Agent execution](design/hagency-time-limits.md).

Owner computers read the server's time from its answers: from `observedAtMs`, in milliseconds, in the body of the answers to a sign-in, to a renewal of the session and to an identity check (`GET /identity`), which this server carries since server #126 and Hagency Desktop reads since Hagency Desktop #291, and otherwise from the `Date` header. Hagency Desktop takes the date only from an answer that carries exactly one `Date`, `Cache-Control: no-store` (every API answer of this server does) and no `Age` other than 0, and the time in the body of an identity check, which a cache could serve, only from such an answer too; the time in the body of the answer to a sign-in or to a renewal, which no cache serves, is read as it comes. A proxy or load balancer in front of the server must therefore pass `Date` and `Cache-Control` through unchanged, must not add a non-zero `Age`, and must not serve API answers from a cache. For a computer with Hagency Desktop #291 against a server with #126, the one requirement that remains is that of `GET /identity`: every renewal ends with an identity check and is held to the earlier end of the two, so a proxy that drops `no-store` from that answer, or adds an `Age`, has every proof read as one a cache may have kept, held to the default thirty seconds counted from its request, whatever the window. Without the server's time a computer cannot tell a longer window from its own clock being behind: Hagency Desktop holds such a proof, and every reply authorization, to the default thirty seconds counted from when it sent the request, holds a proof whose end the server moved on by less than the time that passed to the proof before it, and refuses none. It asks for the longer window at every renewal all the same (Hagency Desktop #291), so the end the server states moves on with its clock. Builds before Hagency Desktop #291 asked for thirty seconds after each answer without a date, while the server's session could keep a longer end it gave earlier: from Hagency Desktop #279 up to the build before #291, a computer could then hold no proof after a sleep or a restart until an answer carried the date again, and #279 without #284 also had none for about a minute after each sign-in or restore. So behind a proxy that drops the date, or drops it at times, do not raise the window while computers run such a build: they do not read the time in the body. Hagency Desktop 0.5.0-rc.19 instead allows such a proof no more than 31 seconds on its own clock: it refuses the proof of a session with a longer window (`authorization_time_window_unavailable`), and on a computer whose clock is behind by more than a second it refuses even a proof of the default window.

A withdrawn (fenced) Agent reservation is not given back, so each one leaves a record of when and why in `hagency_agent_v1.management_agent_fences`: `fenced_at_ms`, a `cause` of `dependency` (a row the reservation depends on changed: a revoked session or device, a closed grant, a withdrawn pool) or `service` (the service decided: a start that ran out of time, a cancelled request, a reservation its executor no longer holds), and `facts`, a JSON object with the state of those rows at that moment (`sessionRevoked`, `sessionEnded`, `deviceRevoked`, `deviceGenerationChanged`, `ownerActive`, `requestState`, `allocationState`, `grantState`, `poolGrantState`, `poolState`, `setupState`, `planState`, `projectActive`, `roomActive`, `startEnded`). The one that is not as it should be is the reason. Reservations fenced before this record existed have none.

An allocation or a grant keeps its state when its time runs out, so the record also says how long before the fence the reserve command, the allocation, the allocation's grant and the pool grant had ended (`reserveEndedMsAgo`, `allocationEndedMsAgo`, `grantEndedMsAgo`, `poolGrantEndedMsAgo`). A negative value means that time was still ahead, so it was not the reason; a pool Agent's later grants can carry its reservation past the end of its reserve command. A fence the service made names in `source` the part of the service that made it:

- `project_sweep`, `pool_sweep`: the sweep that runs on each call of the computer that holds the reservation found that its request, reserve command, allocation, grant, setup or authority had changed or ended, or its device or session had (for a pool Agent: its pool grant, or a successor reservation that was refused).
- `runtime_sweep`: the start of the Agent's process ran out of time (for a reservation that is not renewed each period).
- `runtime_readiness`: the start of the process, or the reservation, was no longer live, and nothing kept the Agent. `runtime_codex`: the contribution behind the Agent no longer offers the runtime it runs.
- `matrix_readiness`: the check before Matrix work found the reservation no longer live, for example because its time was over, and nothing kept the Agent. `matrix_membership`: its Matrix membership had been fenced. `matrix_identity`: the Agent, or its room and space, no longer matched the reservation. `matrix_observation`: its room could no longer be read as the project's or the pool's room. `matrix_pool_invitation`: the pool room's invitation of the service was refused.
- `executor_delivery`, `executor_result`, `executor_acknowledgement`, `assignment_read`: the computer was sent a command, reported a result, had it acknowledged, or read the assignment, for a reservation that nothing kept any more.
- `request_cancelled`: the manager cancelled the request.
- `ledger_replaced`: the computer's ledger was replaced. A message still waiting for one of the computer's pooled Agents ends with it (`assignment_authority_changed`, as one that arrives later), so that its sender reads the end at once.

A fence by a rule of the database has no `source`, and neither has one made by a server from before migration `2026-11-27-000158`. The down step of that migration keeps every record; while it is down, a new record has neither `source` nor the four times.

A fenced process of a pooled Agent leaves the same kind of record in `hagency_agent_v1.management_shared_runtime_fences`: `fenced_at_ms`, a `cause` of `dependency` (a rule of the database did it: the Agent was stopped, or its reservation was withdrawn) or `service` (the service did it: it found the lease over, or the time bound gave the process up), and `facts`. Where a reservation's record names in `source` the part of the service that fenced it, a process's record names in `stopSource` who ended the process: `computer` when its computer reported the stop, `time_bound` when the server's time bound gave it up, `server` for any other decision of the service or a rule of the database. Beside it, `released` counts the process's messages that were given back to the queue, and `releaseFailed` those that met the conditions for that and could not be given back (these three from migration `2026-12-01-000169` on). Its other facts are `stateBefore`, `stopped`, `leaseEndedMsAgo` (how long before the fence the activity lease had ended; negative when the lease still had time, so the lease was not the reason), `startWindowEndedMsAgo`, `controlMode`, `assignmentState`, `reservationFenced`, and how many messages the process had been given that never began (`workNeverStarted`) or whose outcome is unknown (`workUnknown`). Read it to tell which limit ended a run. The down step of migration `2026-11-26-000156` stops new records of both kinds and keeps the existing ones.

A message whose process ended before its turn began is given back to the queue and offered again (rule 3 of [Time limits of Agent execution](design/hagency-time-limits.md)) only when `enable_shared_demand_reoffers` is set under `[management]`. It is off by default and takes effect only together with the demand retry switches, which keep working when it is off. Switch it on only after a release that reads the computers' `reoffers` field has been in service. A message is given back only while its Agent can serve it, by the same rule by which the chat status offers its sender to send a message again (the reservation stands and its time is not over, the executor's ledger was not replaced, the Agent runs and is a verified member of the room; `shared_agent_serves()` and the service's check of the reservation, which the chat status reads on the reservation a copy of the message would meet; for a release the service makes its check just before the fence and passes the result, with its clock, to the database in `hagency.shared_release`), and only while no budget was applied to the Agent; a Stop gives nothing back. A message its sender has recorded as sent again to the Agent (`management_shared_sent_again`) is never given back or retried, as its copy runs instead: one given back before the record ends as if no retry had been asked for (`retry_not_requested`). A message given back keeps its 24 hours, counted from its arrival: the process of its retry is given it only within them, and gives it up when they are over, as any work it never began (`event_expired`, see `queue.event_ttl_ms` below); work given up so is never given back. While it is on, discovery lists `shared-demand-retry-v2`, and the service logs, by ids and reasons only, each message given back (`message given back to the queue at its process's fence`) and each one that could not be: a warning, `message could not be given back to the queue; it ends as before`, with the message's `demand` and `work` ids, its process (`runtime`) and the SQLSTATE (`kind` `release_failed`; when the search for such messages failed, `release_search_failed` with the process only). Such a message then ends as before, and the fence record of its process counts it in `releaseFailed`. On or off, it also logs each message given back that the queue later ends without its turn (`message that was given back to the queue ended`, with the reason from its block: `retry_lapsed`, `retry_not_requested`, `retry_exhausted`, `reoffer_unsupported`, `retry_unsupported`, `time_bound_stopped`, `budget_applied` or `head_changed`); one that is stopped or expires ends as any waiting message does, without this line. A fence of its reservation (migration `2026-11-29-000162`) and a replaced ledger end it the same way. When the Agent's budget queue records the message's end before its wait for its executor is over, the line is written as for the block, with `budget_applied`. To go back: switch it off and restart the service; wait until no message still waits for its executor after its process stopped (one given back, one whose process said that it takes messages back and stopped before it was given the message, and one whose attempt never reported a process), that is until this query returns 0. Each one ends within minutes, when its one bounded wait ends, on or off. An older binary would end at once a message whose process had reported (one given back among them) and for which no retry was opened yet, without the retry its executor may still ask for; one older than migration `2026-11-28-000160` would also wait for the evidence of a start that never reported a process until the message's own time ends:

```sql
SELECT count(*) FROM hagency_agent_v1.management_shared_intake q
JOIN hagency_agent_v1.management_shared_demands d ON d.intake_id = q.id
JOIN LATERAL (
  SELECT runtime_id FROM (
    SELECT 0::bigint AS retry, runtime_id FROM hagency_agent_v1.management_shared_demand_starts WHERE demand_id = d.id
    UNION ALL
    SELECT retry, runtime_id FROM hagency_agent_v1.management_shared_demand_retry_starts WHERE demand_id = d.id
  ) x ORDER BY retry DESC LIMIT 1) s ON true
JOIN hagency_agent_v1.management_shared_runtimes r ON r.id = s.runtime_id
WHERE q.state = 'pending' AND r.state = 'stopped'
  AND NOT EXISTS (SELECT 1 FROM hagency_agent_v1.management_shared_demand_bindings b WHERE b.demand_id = d.id)
  AND NOT EXISTS (SELECT 1 FROM hagency_agent_v1.management_shared_demand_blocks k WHERE k.demand_id = d.id);
```

Then move the binary back, to the release that reads `reoffers` or a later one; going further back needs every demand start that carried `reoffers` finished, because a computer sends a saved start again with its original bytes and older releases refuse the field. That refusal (`invalid_management_payload`, HTTP 400) records nothing and Hagency Desktop ends nothing on it: it sends the same start again at each pass and the server keeps offering that message as the Agent's oldest, so the Agent runs none of its later messages until that message's 24 hours are over or the Agent is stopped. Run the down step of `2026-12-01-000169` only after the binary went back, if at all, because the release applies that migration again when it starts. The down step removes the trigger that gives messages back, restores the guards it relaxed and the earlier fence record, keeps the work-start guard's refusal of work that was given back, and keeps `management_shared_demand_released_bindings` with its guards and functions. Without it an older binary gives nothing back, because only this release sets the session setting the trigger needs (`hagency.shared_demand_reoffers`).

To find a message that could not be given back later, for example once the log has rotated, read the fence records that counted one in `releaseFailed`. Each row is a message that the ended process still holds and that never began, by ids only:

```sql
SELECT f.runtime_id, f.fenced_at_ms, x.demand_id, x.work_id, q.event_id
FROM hagency_agent_v1.management_shared_runtime_fences f
JOIN hagency_agent_v1.management_shared_demand_bindings x ON x.runtime_id = f.runtime_id
JOIN hagency_agent_v1.management_shared_work w ON w.id = x.work_id
JOIN hagency_agent_v1.management_shared_demands d ON d.id = x.demand_id
JOIN hagency_agent_v1.management_shared_intake q ON q.id = d.intake_id
WHERE (f.facts::jsonb ->> 'releaseFailed')::bigint > 0
  AND w.started_at_ms IS NULL;
```

When a sender's client has sent a message again to some of its Agents, it records that in `hagency_agent_v1.management_shared_sent_again`: one row for each message and Agent (`room_id`, `event_id`, `agent_mxid`), with the sender (`sender_mxid`), the first copy named (`copy_event_id`) and `recorded_at_ms`. The room's status then stops offering that message to its sender for that Agent once the message has ended without a turn. Where messages are taken back (above), a message recorded so is also never given back or retried; nothing else that runs a message reads the table. Nothing deletes these rows, and that is deliberate: they are kept, as the rows of messages in the clear (`management_shared_intake`) are, without end, and a message in the clear that is still among its sender's 16 newest would be offered again if its row were gone. The table grows by one row for each message and Agent sent again. The down step of migration `2026-11-30-000166` drops it with every row; run it only once the server runs a binary from before that migration.

A record never stands in the way of its fence: when one cannot be written, the fence goes ahead without it. From migration `2026-11-28-000160` on, the database then writes a warning to its own log, naming the ids and the error's SQLSTATE and nothing else: `agent_fence_record_failed intent=… request=… sqlstate=…` for a reservation, `shared_runtime_fence_record_failed runtime=… assignment=… sqlstate=…` for a process. The service does not see these warnings (its database driver does not pass them on), so look for them in the PostgreSQL server's log, which keeps warnings at its default `log_min_messages`. The down step of that migration drops such an error without a warning again, as before. From migration `2026-11-29-000162` on, the rule by which a fence ends the messages that wait for its reservation warns the same way and never stands in the way of the fence: `fenced_assignment_waits_not_ended assignment=… request=… sqlstate=…`. The messages it could not end stay waiting in the database, and the chat status reads them as ended by the fence all the same. A reservation's record that cannot read when its reserve command ended is written without `reserveEndedMsAgo`, with `agent_fence_reserve_end_unread intent=… request=… sqlstate=…`. The down step of `000162` drops that error without a warning again, as `000160` did. Migration `2026-12-01-000169` re-creates the rule for a process with the same warning, and its down step puts back the rule of `000160`. Diesel reverts the newest migration first: to undo an older migration, undo the newer ones first, `000169` among them. `000169` is newer than `2026-11-30-000164` to `2026-11-30-000167` and touches nothing of theirs, nor they of it, so going back from it takes its own down step alone (a test compares the schemas). A database that ran an earlier draft of the re-offer numbered `2026-11-28-000161` or `2026-11-29-000163` lists that version with no migration. `000169` makes the draft's changes again over them, to the same schema, and Diesel stops at that version on the way back: once the down step of `000169` has run (it undoes what the draft did), delete the draft's rows (`DELETE FROM public.__diesel_schema_migrations WHERE version IN ('20261128000161', '20261129000163');`) and go on.

Configure unstarted offline request age with `queue.event_ttl_ms`: 24 hours by default, bounded to one second through thirty days, measured from trusted AS receipt time. Routing retries do not reset it. It does not apply to a message to a pool Agent, which waits a fixed 24 hours (see [Time limits of Agent execution](design/hagency-time-limits.md)). Work that a pool Agent's process accepted and never began is the process's for those 24 hours too: the first step of that process after them that could begin it (its work poll, a start of the work, or a renewal of its activity lease, which a live process makes about every ten seconds) gives the work up (`cancelled`, with the time in `hagency_agent_v1.management_shared_work_expiries`), and the message reads as expired (`event_expired`); that start, and any later one, is refused. For an Agent with periods the same steps give such work up once its period has turned, and its message reads as expired too; the record's `cause` says which (`day` or `period`, from migration `2026-11-30-000164` on). The down step of `000164` drops that column and keeps every record; run it only once the server runs a binary from before it, as this release fails to record work it gives up without the column. An older binary runs on a database that has the migration, and gives up work at a period's turn without a record, which then reads as never started. Expired requests cannot be polled, acknowledged or start new model/tool actions; known original results of started work still require current authority for settlement and delivery. Unknown work and usage holds are not released automatically. Device poll requires `bindingId` for the explicitly started Room. Observed owner membership/link loss or removal of the puppet moves the binding through leaving to confirmed left, advances generation and revokes old dispatches. Suspended bindings are also reconciled. Matrix observation failures retain pending state; confirmed loss triggers durable departure, not automatic rejoin. Restore real authorization and explicitly rebind/re-adopt after confirmed left. Ordinary service pause remains separately resumable. Sending also checks the puppet's current `m.room.message` power level; replies blocked by observed revocation do not automatically send after permission restoration.

A pool Agent that is renewed each period reads its periods with the time zone database built into the server (the `chrono-tz` crate, pinned in `crates/agent-service/Cargo.toml`). An Agent whose calendar names a zone this database does not know can take no step of its work: every work poll, step of work and lease renewal of its processes is refused (`invalid_resource_grant_calendar`), so a turn under way ends with its lease, its work as `unknown`, and its process is fenced for good, while messages to it are still taken in and wait until their 24 hours are over. The other Agents are not held back, the status of its rooms is read as ever, and the demand polls and every read of whether its reservation stands log a warning naming that Agent's assignment. Its fence, the cleanup of its processes and the receipts of their stops are still delivered and recorded, so it can be fenced and cleaned up, though a process the server still holds as running is cleaned up only once it stops or the Agent is stopped or fenced: the time bound stops an attempt at most 180 seconds after its last evidence, but not a first process. The executor command, runtime, attempt and Matrix polls pass over any of its commands, processes or room membership checks that would grant it authority, with a warning naming them, and serve the other Agents of its computer; the runtime poll issues no first process for it. A new grant naming such a zone is refused (`invalid_resource_grant_calendar`). The same holds for an Agent whose zone the database knows but whose rules changed during its grant's period (a new offset, say), so that the grant no longer reads its period as it was stored: its steps are refused, the demand poll passes over it with a warning naming its assignment, and its periods are read with the new rules. So before moving to a server built with another version of that crate, check that the new version knows every zone the stored calendars name, and which of them its time zone database release changes: `SELECT DISTINCT calendar::jsonb->>'timeZone' FROM hagency_agent_v1.management_agent_recurring_terms;` lists them, to compare with the zones of the time zone database release that version carries.

Hagency Desktop before #304 (0.5.0-rc.19 and every earlier version) reads every message that ends as `cancelled` as its owner's stop, and stops the Agent on that computer, in all its rooms. A message to a pool Agent also ends so when the Agent's binding to its room ends (`room_authority_changed`: the Agent removed from the room, or the room's authority lost) while the owner's computer has been offered the message and has not started it. Such a computer then starts nothing for that Agent, although its run control still reads running, until the owner presses Stop and then Run on it. Upgrade the computers that run pool Agents to a Hagency Desktop with #304 before removing pool Agents from rooms; an Agent stopped so runs again after Stop and Run. Hagency Desktop 0.5.0-rc.19 also never gives back the place that a start it saved for a message in the budget's queue holds: once that start can no longer be made (the message's period over, its room binding gone, the Agent stopped), every later message of that Agent in the budget's queue waits on that computer until its 24 hours are over, also after Stop and Run, as the place is not tied to a run. Later versions give the place back once the server reads an end for the message; upgrading is the only way out on such a computer.

## Worker health and shutdown

The server exposes three probes with distinct purposes:

- `/healthz` is liveness: the process is serving HTTP. The image
  `HEALTHCHECK` uses it, so a transient database, Pasion or Matrix problem
  never restarts the container and drops Matrix sync and OIDC with it.
- `/readyz` is readiness for traffic. It returns 503 until the startup
  AS roundtrip succeeds, and afterwards 503 while the Hagency database or the
  embedded Pasion database fails a `SELECT 1` (2 second timeout each). Results
  are cached for 5 seconds and shared by concurrent probes, so probe frequency
  does not add database load. The body names each dependency as `ok` or
  `unavailable`. Load balancers should route on it.
- `/workers-healthz` is for alerting. It requires the startup roundtrip and
  live queues: three consecutive failed passes, unexpected queue exit or 60
  seconds without activity return 503; successful idle passes remain healthy.
  When the embedded Pasion worker is configured, `pasionQueue` is `unavailable`
  during a worker restart or after 30 seconds without a successful polling cycle.
  This also makes the probe return 503.
  An upstream outage (for example a Matrix rate limit) can fail it for a while
  without the process being broken, so alert on it rather than restart on it. This measures queue operation and observed
failures, not active probes of every external dependency. Aggregate responses
contain queue names, fixed error codes and ages, without identities or content.
The `membership` queue's pass also gives up pooled processes that stayed
silent past their grace. One it cannot give up does not hold back the others: it
is logged (`Shared attempt time bound failed`, with its runtime id and error
code), the pass counts as failed (`shared_attempt_timeouts_failed`), and the
next pass tries it again. A computer's attempt polls first give up that
computer's silent processes the same way, inside their own transaction: one
they cannot give up is logged with the same line and rolled back alone, and
the poll goes on.
The same pass ends a pooled message that waits for its computer after its
process stopped without its turn (rule 3 of the time limits): one whose
start was given up without its process ever reporting, and one whose start
said that its computer takes messages back. Both wait once, a bounded time:
180 seconds after the process was given up, or after the computer's first
request for a retry when that came later. A message still waiting for its
computer's report or for the start of the retry it asked for then ends, as
never started or, when its start said that its computer takes messages
back, by its wait (`retry_lapsed`). Once a budget was applied to its Agent,
either ends because of that budget (`budget_applied`), and the Agent's queue
records the end as `head_changed`, the end of every message the earlier
protocol had started. Either way its sender is offered to send it again only
while the Agent can serve a new message. A message that has already ended
(its 24 hours, a Stop, a fence of its reservation, a replaced ledger, the
end the Agent's budget queue recorded) keeps that end. One it cannot end
is logged (`Shared message wait bound failed`, with its demand id and error
code), and the pass counts as failed in the same way.

SIGTERM stops new work admission, keeps the internal Matrix listener alive for
up to 35 seconds while claimed uploads/sends save their receipts, then stops
HTTP and Pasion. Compose allows 75 seconds. Timed-out work remains unknown and
is never automatically retried. Stop old writers before the chunk-storage and
Board v7 upgrades; mixed old/new writers are unsupported. Large histories need
a maintenance window for the transactional migration.
Final send-claim admission is checked after database and identity row-lock waits.
An admission minted before shutdown belongs to the drain even if its transaction
commits later; a waiter that has not passed this point cannot acquire send custody.

File capacity counts at most 4096 unsettled deliveries and 128 MiB per owner;
sent/cancelled records retain permanent witnesses without consuming active quota.
Unknown records still consume both quotas. Removing a Board attachment retains
its identity, original size, SHA-256 and receipt, clears its payload and frees
the active 20-file/40-MiB allowance. Physical reclamation follows normal VACUUM.

Browser login budgets use the direct socket IP, ignoring untrusted forwarding
headers. Users behind one reverse proxy share that peer's budget unless the
proxy is listed in `trusted_proxies` (IP addresses or CIDR networks, empty by
default). For a request whose socket peer is listed, the budget belongs to the
right-most `X-Forwarded-For` hop that is not itself listed; entries left of it
are client-supplied and ignored. List only proxies that append the peer they
received to `X-Forwarded-For`, and never a network that clients can reach the
listener from directly. Requests rejected before any upstream call (wrong
content type or no usable bearer token) count against a separate, larger budget
so they cannot lock out valid sign-ins. A fresh OAuth sign-in that waits for
Matrix provisioning holds one of a few dedicated slots instead of the shared
sign-in pool. Pasion receives the same verified client address. See [dependency security](DEPENDENCY_SECURITY.md)
for the remaining upstream risks and the expiring CI review policy.

BFF reads and writes both require the original CSRF token; `/session` remains
the Cookie restoration endpoint. Hagency logout revokes the original session
and token, without issuing an unbound Pasion Cookie SSO logout. SSO can be ended
separately on the Pasion account page. A revoked HttpOnly session ID may remain
until expiry or the next binding, but the server immediately refuses it; a late
logout response does not overwrite a newer login Cookie.
