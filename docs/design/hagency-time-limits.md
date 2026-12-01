# Time limits of Agent execution

- Date: 2026-11-26
- Status: accepted. The last section says which rule is implemented where and
  which is still open.
- Scope: `hagency-server` (Agent service) and the owner daemon of Hagency
  Desktop. Desktop's ADR 0016 points here for the rules and records the
  daemon's side.

## Why this exists

Every authority the server hands to an owner's computer ends by itself, so
that a computer which is switched off, signed out or taken away cannot keep
acting. Those ends grew one at a time, each with a number of its own, and three
production failures came from the way they met:

1. A computer that was busy for about 25 seconds lost every Agent, because a
   proof of sign-in was trusted for 30 seconds and every lease was cut to it.
2. After the proof was lengthened to two minutes, the daemon made a new local
   session for every call, reached its limit of sixteen, and refused its own
   calls.
3. One such refusal ended a process that had just accepted a message. Nothing
   offered the message again, and its sender was told it would not be retried.

None of these was a wrong number. Each was a rule that nobody had written
down. This document is that rule set. A change to a time limit is a change to
this document first.

## The rules

### 1. Two clocks, and what each is for

Everything the server gives a computer is either **held** or **offered**.

**Held** is what cannot be given again once lost. There are exactly three
such things: the session, an Agent's execution lease, and the activity lease
of a process that is working on a message. Losing one of these while a run is
under way leaves a run whose end nobody knows.

**Offered** is everything else: a command to start a process, every ticket, a
command, challenge or grant that a poll hands out together with the lease
that keeps other polls from it, and work that has not started. Missing an
offer costs one more delivery or one more attempt, and nothing else.

The two have different clocks:

| | Clock | Ends at | When it is missed |
|---|---|---|---|
| Held | the **authorization window**: how long the server trusts a proof of sign-in without hearing from the computer again. 30 seconds by default, up to two minutes when the host is configured for it and the client asks in the way that says it can use one (rule 6) | never later than the session's end, and the session's end is never more than one window after its last proof | the run is unknown; nothing is run again |
| Offered | the **claim window** (`CLAIM_WINDOW_MS`): a fixed 30 seconds | `now + 30 s`, or the session's end when that is sooner. Some kinds are cut to something else (see the table of limits): a command that starts a process and the challenge that checks an Agent's Matrix membership end at `now + 30 s` or the end of the reservation they run under, and the poll hand-outs of allocation and parent commands and of replies use the plain 30 s | it is offered again (rule 3) |

Consequences that are intended:

- A computer loses nothing it holds while its silence is shorter than the
  lead it had when the silence began: the window, less the time since its
  last renewal, and never past its access token's expiry. A computer that
  renews every few seconds therefore rides out a silence of nearly one
  window. This is the only purpose of a longer window.
- A longer window makes no offer slower to come back: a start that failed is
  tried again after the claim window, whatever the authorization window is.
- A computer that is gone is noticed after at most one authorization window.
  The window is therefore also the longest time a revocation at the identity
  service can go unnoticed. A sign-out or a device revocation on this server
  takes effect at once.
- The commands that start a process (the first one of a run and each later
  attempt) are long-lived records with an end written into them, and every
  later command quotes the first. Because they are offers, their
  `expires − issued` never exceeds 30 seconds, and a binary that predates a
  longer authorization window can read every command a later binary wrote.
  The command that reserves an Agent in a pool is not an offer of this kind:
  it ends with the reservation (the pool's period or the end of the
  delegation) and no rule here changes it.

### 2. A session's end only grows

A renewal never makes a session end sooner. A proof that would end earlier
than one already accepted (an older access token that arrives late, a window
the operator lowered, a clock that was set back) leaves the session as it is,
and the session runs out by itself.

Ending a session early is a revocation and nothing else. An Agent's
reservation is fenced when something it stands on is withdrawn: its session,
device or user is revoked, its device is registered anew, or the request,
grant, pool, plan, project or room behind it ends. It is never fenced because
a number became smaller.

A fence is not undone, so it is never silent. The fence of a reservation and
the fence of a process each leave a record of when it happened, whether a rule
of the database or the service did it, and what things looked like at that
moment (`OPERATIONS.md`). For a reservation that is everything it stands on,
how long ago its reserve command, allocation and grants had ended, and, when
the service fenced it, which part of the service did. An allocation or a
grant keeps its state when its time runs out, so only those times tell a
reservation fenced for its time from one fenced for another reason. For a
process it is, among other things, how long its lease had been over.

A session never ends later than a proof that was accepted for it allowed:
its end is the latest `min(access token expiry, time of proof + window)` among
those proofs, so it runs at most one window past the last proof. It can lie
past the expiry of the token that was presented last, when an earlier token
allowed it.

A renewal is answered with the end the session has, because the server cuts
every lease to that end and the computer refuses a lease that outlives the
end it was told. One reader can be outrun by this: a client that reads no
window longer than 30 seconds (Hagency Desktop before 0.5.0-rc.19) and takes
over a session that a newer client renewed cannot read the answer until the
session's end is within its reach. That is at most 90 seconds, once, and
nothing is running on that client yet.

### 3. What can be redone is redone; what cannot is never guessed

The line between the two is **the start of the turn**: the record the server
makes, at the computer's request and before the Agent's program is given the
message, that work on it begins. The rule rests on one premise about the
computer: a turn begins only for a start the server recorded for this work,
under this process's activity lease; the computer takes an earlier record
only after its own ask of the same attempt got no answer.

Before the start everything is redone:

- **A start of a process that was not claimed, or that failed before its
  process reported**, is reported as `not_started` once its claim window has
  ended, and the same message goes to a new attempt.
- **A process that ended before the turn began**, whether or not it had been
  given the message, is reported as stopped, and the same message goes to a
  new attempt, if the computer said, when it started that process, that it
  takes messages back, and the operator has this switched on (it is off
  unless configured; see "Bringing the re-offer into service" below for the
  switch and the way back). Whether a turn had begun is not taken on the
  computer's word: the server reads its own record. A start is recorded only
  for a process that holds a live lease, a fence ends the lease, the server
  makes one change at a time, and it never records a start for a message it
  took back; so, with the premise above, a fenced process whose message has
  no recorded start never began it and never will. At the fence the server
  takes the message back from that process, keeping a record of what it had
  handed out, while the Agent can serve it: by the same rule that decides
  who is offered a message sent again (below), and only while no budget
  change was applied to it. So a Stop gives nothing back: it ends the
  Agent's processes, the message a process held ends as before, and the
  waiting messages are cancelled. A message taken back is a waiting message
  again in its old place: a Stop cancels it with the others, and its time,
  its period, a fence of its reservation and a replaced ledger end it as
  they end any waiting message. It keeps its 24 hours, counted from its
  arrival: the work a later process is given for it is given up when they
  are over, as any work never begun (after the start, below), and work given
  up so is not taken back again. If a budget change
  is applied to the Agent first, it is no longer offered and ends as every
  message the earlier protocol had started when the budget was applied
  (see the state of the implementation): its status says so at once, and
  the budget's queue offers the next message. While a process holds a
  message that it has not begun, from a start that said it takes messages
  back, the message after it is not offered yet: if the first is taken
  back, it runs first, in the next process, and the next one follows it
  there. Offered earlier, the next message would name a process that is no
  longer the last one, and would have to end. The hold adds no wait of its
  own: a process is given one message, and a start of the next one needs
  that process stopped, so the next message runs only after it, held or
  not. It ends with that message or that process: when the turn begins, at
  the process's fence (a Stop, the end of the reservation, the end of its
  activity lease, the time bound once it goes silent), at its process's
  first step (work poll, start or activity renewal) after a pool Agent's
  period has turned (which ends work from the earlier period) or after the
  message's 24 hours are over (which gives up work never begun, below), or
  when a budget is applied to the Agent. So a
  process that keeps renewing its lease and never begins its message (one
  whose room key never arrives, for example) keeps the Agent's later
  messages waiting for at most that message's 24 hours; a Stop of the Agent
  ends that sooner. Ending the hold earlier would not let the next message
  run, and would let it end once the first is taken back.
- One message has its first attempt and at most three more. While an attempt
  is being offered again, the room shows the message as waiting for the
  Agent, never as failed.
- **An answer that did not arrive** is asked for again with the exact same
  request, and the server answers a replay with what it already did. A
  start answers `newlyStarted: false` only for work whose start was
  recorded: both start routes, the plain one and the one with the thread's
  context, refuse work that ended before it began
  (`shared_work_not_started`), so a computer can take `false` for proof
  that the work began. Hagency Desktop 0.5.0-rc.19 meets the plain start's
  refusal (409 `shared_work_not_started`) as it meets
  `shared_work_definitively_not_started`: its allocation transport turns the
  refused reply into an error, which is passed up, and the run ends and
  reports a stop.

A new attempt is made only when the computer asks for one with its evidence
that the earlier process stopped, and before it asks for its next message.
The server never hands a message to a computer a second time unasked: a
computer that did not ask has its own record of that message, and would
refuse it. Nor does a message wait for a computer that does not come back. A
message waits for its computer after its process stopped without its turn in
two cases, under one rule: its attempt never reported a process, and the
computer may still report it as `not_started`; or its start said that the
computer takes messages back, and the computer may still report the stop,
whether or not the process had reported. Either report may ask for the event
to be run again, and then the message waits for that retry's start. The wait
has one bound, counted once from the message's first process: 3 minutes
after the later of the end of the grace before that process is given up (see
the table below) and the computer's first request to run it again. A message
that is waiting for its computer when the bound has passed ends then, and no
new attempt is started for it after that; later attempts do not move the
bound. A message that was given to a process is never ended so. That end is
one that a write records: the sweep, the demand poll and the work poll, or
the computer's request for a retry records it once the bound has passed, and
a start of the retry is refused from the bound on. It names its case: a
message whose start said that its computer takes messages back ends by its
wait (`retry_lapsed`), any other as never started (`never_started`), and
either reads `budget_applied` once a budget was applied to its Agent
(below). The status never works it out from the clock, so it is read as soon
as it is recorded, with no claim window added (an end that a poll recorded,
below); until then the message reads as waiting. Its own time and its period
end a message taken back as any waiting message, one claim window late in
the status. An attempt that started in time is not ended while it runs; if
it then ends without its turn, the message ends at once. A computer that
does not take messages back never reads one that was taken back: for it the
message ends, as before. Three kinds of start are therefore not tried again
and end the message: any failed start of an Agent with an applied budget,
whose protocol has no retry; any process that ended before its turn whose
computer did not say that it takes messages back; and any that a computer
does not ask about in time (see the state of the implementation for which
daemons ask for what). For those, and for a message that was taken back and
then ends, the message's status says that the Agent did not process it,
names the Agent, and names the record that ended it. One taken back reads as
any other end of a waiting message of the earlier protocol: state `blocked`,
reason `head_changed`, and as the record that ended it the cause its block
records (`endReason`, below). Hagency Desktop reads that as "did not
process" when the status names the Agent; a released Hagency Desktop up to
rc.19 shows "Message could not start. Check the resource and Agent
connection." instead. Its sender can send it again with one action. A
message sent again is a new message. The server decides who is offered that,
and offers it only while the Agent can serve a new message. A copy goes to
the Agent by its Matrix ID, so this is read on the reservation the copy
would meet: the Agent's live one, whichever one the message was given. A
pool Agent reserved again (a successor) keeps its Matrix ID, and a copy
reaches its new reservation; a new request is a new Agent with a new Matrix
ID. The Agent can serve a new message when that reservation stands, by the
same check that a new message meets when it arrives and that the polls make
before they offer one; its executor's ledger was not replaced, it has not
been stopped, and it is a verified member of the room. A reservation stands
while neither it nor the intent behind it is fenced and its time is not
over. That time is its reserve command's end; for a pool Agent that follows
its pool's grants (a recurring one, or any one under grant succession), the
end of the run of grants it was reserved under, so at the turn of a period
it serves again once the next grant is in place; for a project Agent, also
the end of its allocation and of that allocation's grant. An Agent with an
applied budget serves too, through its own queue. The offer is part of the
status of the reader's 16 newest messages in the room (their own, and every
message to an Agent they own), or in the thread when the read names one, so
a thread's read lists its own 16. Each message comes with every Agent's row
of it, so that no message is listed, nor offered, for only some of its
Agents; a message that waits for a computer that can read it (an encrypted
one) counts among the 16 as well, and is listed in its thread too (Matrix
keeps a message's thread outside its ciphertext). So does an encrypted
message that is about no Agent, until the owner's computer has read it: the
server cannot tell. While that computer is away, such messages can push an
earlier one about the Agent out of the room's 16; a read of that message's
own thread (`executionThread`, which for a message outside a thread is its
own event ID) still lists it to a reader who is shown it, unless the message
is the root of a thread: a root's event ID names its whole thread, whose read
lists the root only while it is among the thread's 16 newest listed messages.
Once the computer has read such messages, also past their 24 hours (below),
those about no Agent are set aside and leave the 16.
An older message is not offered by that read. A computer may never read some
of them: those for an Agent that did not run when they arrived or was
stopped since (a computer is given a message to read only while its Agent
runs, and an Agent run again after a stop has a new device, which has no
keys for the messages sent before it existed: Hagency Desktop then leaves
such a message unread), and those for a reservation fenced for good. A
message whose rows are all such unread ones takes no place among the 16; the
read lists the newest 16 of them besides, so a read lists at most 32
messages. So while an Agent of the room is stopped, or waits to be started,
messages about no Agent leave the 16 once the computers of the Agents that
run have read them, as they do in a room without such an Agent. The cost: a
message about the stopped Agent alone, which the server cannot tell from one
about no Agent, is listed only while it is among the newest 16 of them (a
read of its own thread still lists it, unless it is a thread's root), and a
message that a running Agent's computer cannot decrypt keeps its place among
the 16 for its seven days.
Hagency Desktop keeps the offers of the latest read of each scope (the room,
or one of its threads): a later read of the same scope replaces them, and so
drops an offer of a message that it no longer lists; a later read of another
scope replaces what they say only of the messages it lists. Hagency Desktop
reads a message in its own scope only when it is the reader's own and a read
of the room leaves it out, 32 at a time at most, each at most once in 30
seconds and no more once its rows are final, and does not read one again
whose own scope listed nothing until a read of the room or of a thread lists
it (Hagency Desktop's ADR 0016, Known bounds). Like every read of the status,
these reads take no writer lock (neither the server's domain writer nor its
process's). The server takes
a message back only from an Agent that serves by this same rule, read on the
reservation the message was given, and only while no budget was applied to
it. The rule has two parts, and both readers read both: the database's
(`shared_agent_serves()`), the reservation's time included, and the check a
new message meets when it arrives, which in addition holds the reservation
to the command, the people and the device it was approved for. For a message
it takes back, the server makes that check just before it fences the process
and hands the result, with its clock, to the database, which reads its own
part at that time; a fence the server does not make so (a Stop, a withdrawn
request, a replaced ledger) takes nothing back.

A message that ended without a turn is offered by this rule, whichever
record ended it: work that was given to a process that never began it, a
message that was stopped while it waited or arrived while the Agent was
stopped, one whose start failed for good (for an Agent with an applied
budget too), one whose start the computer did not report on in time and one
that was taken back and then ended (both above), one blocked on usage
(below), and one that waited out its 24 hours or its period. Three kinds
differ:
- A reservation fenced for good never serves again: neither it nor its
  intent can be unfenced. A message that waits for it, or arrives after it,
  ends at once (`assignment_authority_changed`), whatever fenced it: a
  replaced ledger, a cancelled request, the sweep at the end of a pool's
  grants. So does a message taken back that waits for it. Its sender is
  offered to send it again only once a reservation of the same Agent stands
  (a successor, above); while none does, it reads `agent_retired`.
- An encrypted message that waits for a computer that can read it is not yet
  a message of the Agent's: its record is a candidate, kept for every
  verified member Agent of its room whatever its run control, as a message
  in the clear is kept for each. The candidate records the run control it
  arrived under (migration `2026-11-30-000165`), and the message ends at the
  step at which a message in the clear ends, and reads so before the owner's
  computer has read it. One that arrived while its Agent did not run ended
  then: `paused` (`paused_at_receipt`, or `manual_start_required` for an
  Agent that waits to be started), or `cancelled` (`before_running_intent`)
  when its Agent's run began after it arrived. One whose Agent was stopped
  while it waited ended at the stop (`cancelled`, `explicit_stop`), also
  once the Agent runs again: its run control is then not the one it arrived
  under, and only a stop and a later run change that. One that waited out
  its 24 hours, or whose Agent's period has turned since it arrived (a
  message is answered in the period it arrived in), ends then, read one
  claim window late as above, and is listed as `expired` (`event_expired`);
  one whose reservation is fenced for good ends at once, as above. Its
  record is kept for seven days, and the status lists it while it is kept,
  never after that, also while no later message has deleted the record yet;
  only the candidates still within their 24 hours count against a room's
  capacity, whatever their Agent's run control. The owner's computer is
  given a candidate to read only while its Agent runs, and then for as long
  as its record is kept: it admits one about the Agent with the end above,
  if it has one, and sets one about no Agent aside. A message admitted with
  an end never runs, so only one read within its 24 hours and its period,
  whose Agent has run since it arrived, can run. A copy can run (it is a new
  message), so its sender is offered to send it again by the rule of every
  other message, and only while the Agent's computer can now read an
  encrypted message. For an Agent that waits to be started, what its manager
  can do is start it: the message itself is never run, as in the clear, and
  its sender is then offered to send it again. Whether the message is about
  the Agent is in its ciphertext, which the server does not read, so its row
  says what it would be if it is, and how a client tells (`addressing`,
  below). It is listed while it waits as well: within its 24 hours, while
  its room binding stands and until the owner's computer has found it is not
  about the Agent.
- An Agent without periods has no turn that lifts a block on allowance
  (below).

The status derives each such end when it is read, from every record that
can end a message, and writes nothing: a message whose time is over reads as
ended before any poll has recorded it, one claim window (30 s) after its
time is over. A poll binds a message only while its own clock is before
that end, and every database operation of the server commits within 30 s
of its start or is undone (`OPERATION_TIMEOUT` of `hagency-db-runtime`; the
server is not built when that is longer than the claim window). So a
message whose sender is offered to send it again is one that no poll can
still bind and run; only a commit already sent when those 30 s run out can
land a moment later. An end that a poll recorded reads at once, as nothing
binds a message after it. One end reads one reason whichever
record holds it: a message that waited out its time reads `event_expired`,
also when the budget's queue recorded it (as `expired`), and so does one
blocked on allowance once its time is over, never the reason of its block,
which says it still waits. A message that the earlier protocol ended keeps that end when a
budget is applied later, also once the budget's queue has recorded an end of
its own for it. A message that it had started and not ended, one taken
back included, reads `budget_applied` as its `endReason` (its reason stays
`head_changed`) once a budget is applied to its Agent. The first write
that comes upon it records that end on the message as the budget's queue
records it: the queue's poll, a stop, or any other write that first applies
the ends a poll would record (a request for a retry, the end of its wait for
its computer, the time bound, a computer's block); a later one leaves the
message as it is.

A block on usage (`usage_unrepresentable`) ends the message at once, with
or without an applied budget. The computer blocks a
message so when it cannot account for the Agent's earlier calls in the
current period (for an Agent without periods, in its whole life): a call
whose usage overflowed or could not be observed, or one it cannot match to
the Agent's assignment. Nothing clears that: neither the owner nor the
sender can change it, and an applied budget counts the same calls, so a new
budget does not either. Waiting out the message's time would therefore
change nothing, and a copy sent in the same period is blocked the same way,
so its sender is offered to send it again only once the Agent's period has
turned since it arrived, and never for an Agent without periods.

A block on allowance under an applied budget (`budget_blocked`) is lifted
by a new budget, and the message waits for one until its time is over.
A copy sent while the budget that blocked it is still the one applied
would wait for the same allowance and end the same way a day later, so
its sender is offered to send it again only once another budget has been
applied, or the Agent's period has turned since it arrived.

Without an applied budget, the earlier protocol blocks every message of an
Agent on allowance, before it is offered, when the Agent's known use in its
period has reached its reservation's tokens, and blocks one when its
computer reports that none of them are left. In a period the known use only
grows, and the reservation does not change, so while that use still covers
the reservation a copy would be blocked the same way and end the same way a
day later, whatever ended the message it copies. The sender of a message
that ended without a turn, whatever ended it (a block on allowance, a stop,
its 24 hours), is therefore offered to send it again only while the Agent's
known use in its current period is below its reservation's tokens (its
period has turned since, or the computer blocked it on tokens that work
still in flight held, which the server does not count), or once a budget
has been applied. One rule holds for every row, in the clear and encrypted
alike. A copy offered after a block on held tokens can be blocked once more
while that work holds them; once it has ended, its use is known and read
here.

Under an applied budget, the budget's queue records the end of a message
blocked on usage as `head_changed` and offers the next message. A
computer keeps only the ends `expired`, `cancelled` and `head_changed` of
that queue, and every version of Hagency Desktop keeps this one. The block
beside that end names the cause. In either lane the status reads such a
message as `cancelled`, with no `reason` and `usage_unrepresentable` as
its `endReason`: a computer's own record of the message reads
`head_changed`, while the room reads the cause. The status reads this end
as soon as the block is recorded, before the queue has recorded its end,
and keeps it when the message's time is over or its Agent is stopped
later; the database records no block of a message that has ended.
Hagency Desktop reads `endReason` first and says that the Agent's usage
could not be accounted for. Hagency Desktop 0.5.0-rc.19 reads the reason
`usage_unrepresentable` as a wait for usage to be confirmed, with nothing
that ends it, and reads the state `cancelled` as an end that will not be
tried again; the state and reason above are chosen so that it shows such
a message as ended.

No message holds a queue that cannot move it: a poll passes over an Agent it
cannot offer a message to and goes on with the next Agent, and the budget's
queue passes over a message whose room binding is gone or that was blocked
when it arrived, and ends one blocked on usage. None of these can be offered
again, and the status reads its end.

Beside its state and reason, a row of the status says:

- `endReason`: the reason of the record that ended it (above). A message
  that still waits, or waits for allowance in its period, has none, and so
  has one taken back while it waits to be offered again. A message of the
  earlier protocol that ended while it waited has the cause its block
  records: `head_changed` (a later process took the Agent's queue),
  `never_started` (its computer did not report on a start whose process
  never reported, or did not start the retry it asked for, in time),
  `retry_not_requested` (its process stopped, and its computer reported
  that without asking for a retry, or the process had reported before it
  stopped, or its sender recorded it as sent again before its retry),
  `time_bound_stopped` (the server's time bound gave up its
  process, which had reported), `retry_exhausted`, `retry_unsupported`,
  `usage_unrepresentable`, `budget_applied` (a budget was applied to the
  Agent after the message had started: read so from then on, whether the
  budget's queue or a block records the end), and, for one whose computer
  takes messages back, `retry_lapsed` (its computer did not come back for
  it in time) or `reoffer_unsupported`. Its state stays `blocked` and
  its reason `head_changed` for each of them but `usage_unrepresentable`
  (above), and a computer reads the demand's state `head_changed`: those
  are what computers and Hagency Desktop read. Of these values Hagency
  Desktop reads only `usage_unrepresentable`, and 0.5.0-rc.19 reads none.
- `canSendAgain`: true when the reader sent the message, a copy sent now
  could run (after a block on usage or on allowance, as above), its Agent
  can serve a new message, the row names the Agent by its Matrix ID
  (`agentMxid`), and the reader has not recorded that they sent it again to
  that Agent (`sentAgain`, below). The client sends the copy to the Agent
  the row names, so a row without that ID offers nothing.
- `sentAgain`: true, on its sender's row only, once the sender has recorded
  that they sent the message again to the row's Agent and the message has
  ended without a turn (it has an `endReason`). The row is then offered no
  more (`canSendAgain`, and `canSendAgainIfMentioned` below, are false) and
  has no `notOfferedBecause`; the copy has a row of its own. Every device of
  the sender reads it, also one that has not yet loaded the copy, so a
  second device does not offer the message again. A record made while the
  message waits says nothing, and changes nothing, until the message ends: a
  message that then runs, or replies, is not said to have been sent again.
  See "Recording a message sent again" below.
- `notOfferedBecause`: present only on a row of the reader's own message
  that ended without a turn and is not offered, in three cases, the first
  that holds; `canSendAgain` is then false. When no reservation of its
  Agent is left that is not fenced for good (above), the value is
  `agent_retired`: nothing a copy is sent to can run it now, and Hagency
  Desktop tells its sender that it can be sent again if the Agent is
  reserved again (a successor, above). When a copy could not run
  because of the message's allowance, whatever its Agent, the value is
  `allowance_spent`: either no budget is applied and the Agent's known use
  in its period still covers its reservation's tokens, whatever ended the
  message, or it was blocked on allowance, the budget it was blocked under
  is still the applied one and its period has not turned. A copy would wait
  for the same allowance; it can be sent again once the period turns or a
  budget is applied. For an Agent without periods the value is
  `allowance_spent_no_period`: only a budget lifts the block. Otherwise,
  when a copy could run and nothing but its Agent keeps it from being
  offered, the value is `agent_unnamed` when the row
  has no Matrix ID for the Agent; otherwise `agent_stopped` when the
  Agent does not run (it was stopped, or waits to be started); otherwise
  `agent_unavailable` (its reservation's time is over, which for a pool
  Agent lasts until its next grant is in place, it is not a verified
  member of the room, or, for an encrypted message, its computer cannot
  read one now). A row without the field is offered, or is not
  offered for the message itself (it has not ended, or a copy could not
  run after a block on usage, which `endReason` names), or is read by
  someone who did not send the message. The field says no more than that:
  whether an Agent is available is the server's decision, not worked out
  by a client from the facts behind it, and which check failed stays with
  the Agent's owner.
- `viewerCanReview`: present only on a row whose outcome is unknown
  (`unknown` or `reply_unknown`). True when the reader manages the Agent,
  or administers its project or its pool: the rule by which the review of
  original task records lists an Agent (with pool Agents included, as
  Hagency Desktop asks for them). A sender who does neither reads false,
  as the review would list nothing for them.
- `addressing`: present only on the row of an encrypted message that was
  never admitted (a candidate, above), whose readers are its sender and
  the Agent's owner. The server cannot tell whether the message is about
  the Agent, so the row says nothing of the message as itself: its
  `state` is `addressing_unknown`, `canSendAgain` is false, and it has no
  `reason`, `endReason` or `notOfferedBecause`. What it would say if the
  message is about the Agent is in `ifMentioned`: its `state` and
  `reason` (always there; the reason is null while the message waits
  only for its Agent), and its `endReason` and `notOfferedBecause` by the
  rules above. These are the states and reasons of a message in the clear,
  among them `paused` and `cancelled` for one that arrived while its Agent
  did not run or whose Agent was stopped while it waited, with
  `agent_stopped` for its sender while the Agent does not run (above).
  `canSendAgainIfMentioned` is what `canSendAgain` would be then, by the
  same rules, the allowance's among them. The client tells from the
  message, which it can read, by `addressing`:
  - `mention`: the message is about the Agent only if its
    `m.mentions.user_ids` contains the row's `agentMxid`;
  - `mention_or_direct`: the sender is the manager of a pool Agent in the
    Agent's own room. The message is about the Agent if it mentions it,
    or if the room's joined and invited members are only the sender, the
    Agent and the Hagency service.

    Those members are the room's when the client (or the owner's computer)
    reads them, not when the message was written. That has a cost: a
    message the manager wrote to someone else in the room while the owner's
    computer was away reads as about the Agent once that person has left.
    Its sender may then be offered to send it again, and a computer that
    reads it after that, within its 24 hours, admits it and may run it.

  A message the client finds is not about the Agent has no line for it.
  The cost is on clients that do not read the field: they show nothing for
  such a row, for a message that mentions the Agent too, rather than a line
  that may be false. Hagency Desktop 0.5.0-rc.19 and every later build that
  does not read `addressing` show no line for a state they do not know,
  and offer nothing for a row whose `canSendAgain` is false. Such a client
  no longer says either, of a message that waits for its owner's computer,
  that the owner has to update or reconnect Hagency
  (`owner_daemon_update_required`, `owner_daemon_unavailable`, now in
  `ifMentioned`), as that line was shown for messages that were not the
  Agent's as well. Once the owner's computer has admitted the message, its
  row is an ordinary one, without `addressing`.

Recording a message sent again. Hagency Desktop sends a copy as a new
message that names the one it copies and the Agents it goes to
(`org.hagency.sent_again`), and each device of its sender stops offering the
first once it has loaded the copy. So that a device that has not yet loaded
it offers the message no more either, the client records the copy once it is
sent: `POST
/hagency/api/v1/management/shared-execution/approvals/sent-again`, under the
sender's session, with `roomId`, `eventId` (the message), `copyEventId` (the
copy, not the message itself) and `agents`, the Matrix IDs of the Agents it
was sent to, 1 to 64. The answer is `{"recorded": [...]}`: those of the
Agents asked about for which the reader now has such a record. One is made
only for an Agent the server kept the message for (in the clear, admitted,
or waiting to be read), and only when the reader sent it in that room; any
other Agent is left out of the answer, with no error. There is one record
for each message and Agent, which keeps the first copy named, so a request
made again, or for another copy, changes nothing and is answered the same
way. A request that cannot be read is refused with 400 (`invalid_room`,
`invalid_event`, `invalid_agents`, `invalid_management_payload`). A server
from before this route answers 404 (`not_found`): the client reads that as
nothing recorded and keeps to the copy's own field. The server cannot check
that the copy exists, so a sender who records a copy that was never sent
gives up only what is theirs: the offers made to themselves and a retry of
their own message (below). Only the sender is shown `sentAgain`, and no
other reader's offers change. The server records a message whatever its
state, also one that still waits, as the client may have sent a copy of it
anyway: such a record is shown, and withdraws the offer, only once the
message has ended without a turn (`sentAgain`, above). Only the re-offer
reads the record, so that a message recorded so is never run again (below);
a message that waits otherwise runs as it would without it. A client posts
each copy it still knows of again after a restart; a request that would
record nothing new (each Agent it may be recorded for has the record
already) is answered from a read, without the domain writer, so such posts
do not wait behind, or hold up, the renewals of running work. The records
(`management_shared_sent_again`, migration `2026-11-30-000166`) refer to no
other table, and are kept without end, as the message's own rows are: a
message in the clear is listed for as long as it is among its reader's 16
newest, whatever its age, and would be offered again if its record were
gone. Nothing deletes them; the table grows by one row for each message and
Agent a sender sends again (see `docs/OPERATIONS.md`).

A record also keeps the message itself from running again, as its copy
runs instead. Where messages are taken back (rule 3), one that its process
still holds is not given back at the process's fence and ends as before.
No retry is opened for it: the evidence that would open one, of a process
that stopped after the message was given back or of an attempt that never
reported a process, ends it as if its computer had not asked for a retry
(`retry_not_requested`). One given back, or with a retry offered, before
the record ends so when it is next read for its computer, and the start of
that retry is refused (`shared_demand_not_current`). The status offers a
copy only of a message that has ended, which none of these has, so this
holds against other clients and requests made out of turn.

After the start:

- **Work that began and whose end is unknown** is never run again by the
  server: it may have acted, or cost something. Its sender is told that the
  outcome is unknown, and decides. This includes a start whose record was
  made and whose answer never reached the computer: the computer did not
  begin the turn, and the server cannot know that.
- **Work that was given to a process that lives on and never begins it**
  (one that waits for a room key that never arrives, say) is the process's
  for its message's 24 hours, the time every waiting message has. The work
  poll hands that process the same work again each time it asks, until
  those hours are over. The first step of that process after them that could
  begin the work gives it up (`cancelled`, with a record of when): its work
  poll, a start of the work on either route, or a renewal of its activity
  lease. Its message then reads as expired (`event_expired`). Nothing of it
  ran: no start was recorded, and both start routes refuse work that ended
  before it began, the start that gave it up too, which keeps the record of
  that end. A process that keeps its lease renews it about every 10 s (see
  the table of time limits), so such work outlasts its 24 hours by about
  that much; one that stops renewing ends by its time bound. The same steps
  give it up, and record it, for an Agent with periods once its period has
  turned, and its message reads as expired as well: a message is answered in
  the period it arrived in. The hours count from the message's arrival, also
  for work given to the process of a retry of a message taken back, and work
  given up at either end is never taken back: the message ends there. It
  ends sooner, never begun, when the process ends: by its time bound once it
  stops renewing, a stop, or a fence of its reservation, which ends its
  unstarted work as `cancelled` (the time bound takes the message back where
  its computer takes messages back and its Agent still serves, above). It
  also ends at the first work poll after a budget is applied to its Agent;
  that end has no such record, and its message reads as never started
  (`never_started`, "What this design does not do"). Its sender is then
  offered to send it again by the rule above.
- **A message has one end, its first.** Whatever ends a message first (the
  budget queue, a stop, its 24 hours or its period, a fence of its
  reservation, a replaced ledger, or the end of its wait for its computer
  with the cause its block records) is the end its status reads, and a later
  one leaves it as it is: each of them ends only a message that still waits,
  and the budget queue records its end on the message as well as in its own
  record. The status reads the budget queue's end before the message's own
  record, so a message that an older server ended again later reads as the
  queue ended it. When a message's 24 hours are over by the time its wait
  for its computer ends, they are its end (`event_expired`): every write
  that would end the wait applies the message's time limits first. A message
  taken back whose time is over is not given a retry, and ends so at the
  next read. An end no poll has recorded yet is read all the same (the
  status works it out, below). A stop ends what still waits (migration
  `000119`), and first records the ends that a poll would record at that
  moment: the budget queue's (also the one the queue gives a message that v2
  started and no work was given for, one taken back included, once a budget
  applied to its Agent has retired v2: `head_changed`, read with the
  `endReason` `budget_applied`), its room binding gone, its 24 hours or its
  period over. So a stop ends only the messages that still wait, and never
  turns an end the status already read into its own. So does the time bound,
  which records those ends first before it ends the message of a process it
  stopped that no work was given for (one whose start did not say that its
  computer takes messages back: such a message waits for its computer's
  evidence, above). It records them under a savepoint of their own: whatever
  keeps them from being recorded (a database failure) is rolled back alone,
  with a warning, and the time bound still stops the process and ends what
  still waits, so that only then can a message whose end was not recorded
  read the time bound's end (`time_bound_stopped`). In the budget's queue,
  where those ends leave a message blocked on allowance as it is, the time
  bound keeps the end the status works out for it: its 24 hours or its
  period over, it records the end the budget poll records (`expired`); its
  room binding gone, its Agent stopped or its reservation fenced, it records
  none; only a message that still waits ends as `head_changed`. A message so
  left reads to its computer, once its process has stopped, as ended
  (`head_changed`, which is recorded nowhere), so that it keeps that end
  rather than send its start again on every walk, while the status keeps its
  own. So does a message of the budget's queue that v2 blocked on allowance,
  that the queue offered and that no start took, once one of those ends
  holds (its room binding gone, its 24 hours or its period over, its Agent
  stopped, also once it runs again, its reservation fenced): the queue no
  longer offers it, and records no end for it but `expired` (its 24 hours
  over, while it is the first), so a start its computer saved for it would
  otherwise hold the Agent's place for good. Its computer reads it as
  `expired`, recorded nowhere, whatever the end: the end the status works
  out can change (a stop first, its time over since), and a computer keeps
  the first end it reads, so it reads one that nothing recorded later
  differs from; never `cancelled`, which a computer before Hagency Desktop
  #304 reads as its owner's stop. Only a message blocked on allowance is
  read so, as nothing records an end on its intake: one that v2 left waiting
  has its end recorded by the next v2 poll or by a stop (`cancelled`, for
  its room binding gone or the stop), which an `expired` read first would
  contradict, and is read so; one blocked on usage is given `head_changed`
  by the budget poll. A computer's report that it cannot start a message
  (its block) keeps
  the end the status reads too, in either queue: it is refused as no longer
  current for a message that has ended, and in the budget's queue, as its
  start is, for one the queue would not offer first now; it is a request of
  its own, in no fence, so a database failure there fails that request as a
  whole, as it fails any other. An Agent whose calendar cannot be read (a
  time zone that the time zone database built into the server no longer
  knows, say) fails none of these, nor a read, nor the intake or a poll of
  another Agent, and each logs a warning naming it. Each stored copy of its
  calendar is read so: its recurring terms, the pool grant its reserve
  command carries, and the commands of its processes. Whether its
  reservation stands, which the intake of a message, the status, the reads
  of its run control and the polls read, is read without the calendar of its
  grant, which is kept as it was validated and bound by its digest; a grant
  that names such a zone is refused as it is published or admitted
  (`invalid_resource_grant_calendar`). The status, a stop, the time bound
  and the intake of a message read it as an Agent without periods: its
  period is read as beginning at 0, so no period end is read or recorded for
  its messages, and the status sets `noPeriod` and sums its use of the
  allowance over its whole life: a sender may then read that only a budget
  lifts a block on allowance (`allowance_spent_no_period`), although the
  Agent has periods. Its other ends are read and recorded as ever, the end
  an applied budget gives a started message included. A stop then ends what
  still waits, also a message whose period may have been over, and names
  each message it ends so in a warning, by its room, event and Agent. The
  demand polls pass over the Agent: nothing is offered for it, its messages
  wait until their 24 hours are over, and the other Agents of its computer
  are offered as ever; a message to it is still taken in and waits, and the
  status lists the room's other messages as ever. Its own processes can take
  no step, though: the command of each carries the calendar, as every one
  with recurring terms does, and each step validates it in full, so every
  work poll of its processes (in either queue), every step of a work given
  to them (acknowledging it, starting it) and every renewal of a process's
  lease is refused (`invalid_resource_grant_calendar`). A turn under way
  ends with its lease: the time bound then stops its process for good, and
  its work ends as `unknown` (`cancelled` if not begun). A message whose work
  had not begun, from a start that said its computer takes messages back, is
  given back to the queue at that fence, as the Agent serves by the one rule
  (its reservation stands); it waits for its computer the bounded time any
  such message waits, and then ends (`retry_lapsed`). Nor does the Agent hold
  back a poll that serves the other Agents of its computer. What takes
  authority away or ends a process is read as it was issued, without the
  calendar of the grant: its fence, the delivery of a process of it for
  cleanup or for its history, and the receipt of a process's stop. So the
  Agent can still be fenced and its processes stopped, though not at once:
  while the server holds a process of it as running, and the Agent is
  neither stopped nor fenced, it reads whether the Agent's authority stands
  before it delivers that process or records its stop, and that read needs
  the calendar, so the process is passed over meanwhile. The time bound
  stops an attempt at most 180 seconds after its last evidence
  (`UNCERTAIN_GRACE_MS`); a first process, which the time bound does not
  cover, waits until its Agent is stopped or fenced. A command, process or
  check whose delivery would grant authority under that calendar (its
  reservation, the renewal of its period, the start of a process, the check
  of its room membership) is passed over, with a warning naming it, by the
  executor's command poll, the runtime poll, the attempt poll and the Matrix
  poll, which serve the other Agents of the computer; the runtime poll
  issues no first process for it. A computer keeps its place in a poll that
  fails, so one command that failed every poll would hold back every later
  one of its kind; an attempt under a budget never carries a calendar, as no
  budget is applied to an Agent with periods. Until its calendar can be read
  again, the Agent answers nothing. The rules of a zone the database knows
  can change too (its offset, say) during the period of a grant, so that the
  grant no longer reads its period as it was stored. Its recurring terms are
  then read with the new rules: the status, a stop, the time bound and the
  intake read the Agent's periods as the database now gives them. Each step
  of its processes is refused as above, a start included, so the demand poll
  passes over the Agent in the same way, with a warning naming it, rather
  than offer a message whose start would be refused. The budget's poll never
  serves such an Agent: no budget is applied to an Agent with periods
  (`agent_period_allowance_fixed`). So check the zones the stored calendars
  name against the time zone database of a server before moving to it (the
  operator notes say how). Two ends are worked out rather than recorded. One
  is that of a message blocked on allowance (`budget_blocked`), whose record
  is its block, which no later end changes. The status reads its end, when
  it is read, in a fixed order: its room binding gone
  (`room_authority_changed`), its 24 hours or its period over
  (`event_expired`), its Agent stopped (`explicit_stop`), its reservation
  fenced for good (`assignment_authority_changed`), a start that an applied
  budget retired (`head_changed`, read with the `endReason`
  `budget_applied`, which the next poll or stop records in the budget
  queue's record). Its reason can therefore change between reads, to one
  earlier in that order: a message whose reservation was fenced reads
  `assignment_authority_changed`, and `event_expired` once its 24 hours or
  its period are over. The other is that of an encrypted message that no
  computer has admitted yet (a candidate, below), whose record holds only
  the run control it arrived under. Its end is read in the order admission
  gives it: its Agent did not run when it arrived (the reason given then),
  its Agent was stopped since (`explicit_stop`), its 24 hours or its period
  are over (`event_expired`), its reservation is fenced for good. A stop
  after its 24 hours or its period were over therefore turns its reason from
  `event_expired` into `explicit_stop`; what its sender is offered is the
  same (nothing, `agent_stopped`, while the Agent is stopped). Keeping the
  first end would need the moment of the first stop after the message
  arrived, and its Agent's period then, for each such message; the server
  keeps neither.
- **A computer before Hagency Desktop #304 reads every `cancelled` as a
  stop.** Its record of a message (the state either queue gives it) carries
  no reason, and Hagency Desktop before #304 (0.5.0-rc.19 and every earlier
  version) reads the end `cancelled` as its owner's stop: it keeps that end,
  and stops the Agent on that computer as well, in all its rooms, under the
  run control the message arrived under. A message that its computer was
  offered and has not started ends as `cancelled` when its room binding
  goes too (`room_authority_changed`: the Agent removed from that room, or
  the room's authority lost), so such a computer stops the Agent then,
  while its run control still reads running, and starts nothing for it
  until its owner stops it and runs it again (Stop, then Run, which gives a
  new run control). Hagency Desktop #304 keeps the end `cancelled` for that
  message alone, and stops an Agent only at its owner's stop. So upgrade
  the computers that run pool Agents before removing a pool Agent from a
  room; one that stopped an Agent so is set right by Stop and Run. The
  server does not read that end as `head_changed` for the computer instead:
  a computer that has already kept `cancelled` for a message refuses a
  different end for it, on each walk of its messages (every version of
  Hagency Desktop does), after an upgrade of the server and again after
  going back.

### 4. A check that cannot be made is not a refusal

On the computer every failed step is one of three things, decided in one place:

| Class | Meaning | What follows |
|---|---|---|
| decided | the server, or a local rule, said no, or the step failed for a reason of its own | the work ends at once, with that reason |
| not asked | the step could not be made now (no free local session, a credential being refreshed, a busy writer) | wait and ask again, until the authority in hand ends |
| no answer | the step was sent and its outcome is not known | ask again with the exact same request |

The server answers 503 for two different things: it could not serve the
request (its database, a worker, a queue, Matrix), or its policy does not serve
the route (an operator switched pooled execution, its issuance or a retry
route off). The first is "no answer". The second is a decision: it is how an
operator drains pooled work and how a computer learns that a route is off. A
status alone does not say which, so the computer keeps the list of the
server's policy codes. A 5xx failure whose code is not on that list is "no
answer": asked again for a bounded while, never taken for a refusal that was
not made.

A local session that was replaced is "not asked" for the step, which can be
asked again under the new one; to the question "does the authority this ran
under still stand" it is the answer, and the answer is no.

Waiting never lengthens an authority and never keeps a local session between
attempts.

Known bounds: the steps of a computer's worker pass run one after another, so
a start that waits for its first report holds every later step for at most the
command's start window (30 s). The daemon keeps at most 16 local sessions, and
its bridge serves at most 64 managers.

### 5. Whose clock

The end of everything is the server's. A session's end is computed by the
server process from the proof, on that process's clock, and is never later
than the expiry of a token that was accepted for it. Every other end is
computed in the database, on the database's clock. The two clocks are expected
to be one machine's or kept in step; a server process whose clock runs ahead
can lengthen a session up to its token's expiry and no further.

The computer holds an end two ways: counted from the moment it sent the
request, with the time the server put in its answer, and read against its
wall clock. The counted time does not advance while the computer sleeps; the
wall clock does, and is the second witness for exactly that. The earlier of
the two ends the lease. The wall clock may only end a lease early: it extends
none and refuses none. The commands of a managed Agent (an Agent's stop,
start, retirement, cleanup or rename, and a project's setup) are taken
whatever the time they were issued (#268, #271). What remains on the
computer is in Hagency Desktop's ADR 0016: two commands wait for its clock
to reach the start of a period, the renewal of an Agent's period and a new
Agent's reservation under a pool's renewal, which the server offers again
until they are taken; and the coordinator protocol's approvals and top-ups
are still refused while the time they were issued is ahead of its clock,
which costs nothing while no route of Hagency Desktop delivers them.

The server's time in an answer is its `Date` header, in whole seconds; every
answer of this server's API carries one, and `Cache-Control: no-store`. The
answers to a sign-in (`sessions/pasion`), to a renewal of the session
(`sessions/current/renew`) and to an identity check (`identity`) also carry
it in their body, `observedAtMs`, in milliseconds since 1970, as the
management answers do (server #126). It is read on the clock the session's
end is counted on, the server process's (a management answer's is the
database's, which counts the ends it carries), after the request arrived
and once that end is set, so no earlier than the time that end was counted
from: `validUntilMs − observedAtMs` is never more than the proof had left
when it was answered, and a later reading only shortens it. A proxy may drop
or rewrite a header, but passes the body it forwards. Hagency Desktop reads
the time in the body in place of the date (Hagency Desktop #291), from an
identity check only when the answer says it was not stored, and the date
only from an answer that has exactly one `Date`, `no-store` and no `Age`
other than 0, so that an answer a cache may have kept is never taken for
the server's time: a stored answer's body is as old as its date. A proxy in
front of the server must therefore pass `Date` and `Cache-Control` through
unchanged and must not serve these answers from a cache. The answer to
`devices/current` does not carry the time: Hagency Desktop, 0.5.0-rc.19
included, reads it strictly and would refuse a field it does not know. It
reads the other three as JSON values, so the field changes nothing for a
build that does not read it.

Without the server's time, a longer window cannot be told from the
computer's clock being behind: Hagency Desktop then holds each proof to 30 s
counted from when it sent the request (and to what its wall clock leaves of
it), and refuses none (Hagency Desktop #246, #279). It asks for the longer
window at every renewal all the same (Hagency Desktop #291), so the end the
server states moves on with its clock, and a proof whose end moved on by
less than the time that passed is held to the one before it. Before
Hagency Desktop #291 it asked for 30 s after each answer without the date,
while the server's session kept a longer end it had given earlier, to an
answer with a date or to the renewal right after one (rule 2). After a
sleep or a restart, the first proof without the date then placed the
session's end up to 90 s before the server did, every proof after it was
held to that, and from 30 s later the computer could hold no proof until an
answer carried the date again, the computer slept again or its process
restarted: its owned Agents stopped, and its running pooled turns lost
their activity leases and were not run again (rule 3). Hagency Desktop #284
did not change that, and Hagency Desktop #279 without #284 also had no
proof for about a minute after each sign-in or restore. So behind a proxy
that drops the date, or drops it at times, do not raise the window while
computers run Hagency Desktop from #279 up to the build before Hagency
Desktop #291: they do not read the time in the body. A computer with
Hagency Desktop #291 reads every proof of a server with #126 with its time
and has no such gap.

Two bounds follow. A computer whose clock is ahead loses that much of every
lease, and a whole lease when it is ahead by a lease's length; that cannot be
told from having slept. Hagency Desktop names a clock ahead of the server's
by the whole window (`execution_clock_ahead`) at every step that needs the
session's proof, at sign-in too, where its daemon's open answers 409 with
that code and the sign-in is asked again at most once a minute (#284). A
renewal answered across a sleep is asked again, not taken as a decision
(#284). And an answer without a date leaves the wall clock as the
only witness: Hagency Desktop counts an Agent execution lease from its
request with the date of the answer that grants it, and holds one that comes
without a date to the session's proof in hand and to what it asked for, so
no lease is refused for a clock behind (#246). A reply's authorization
without a date is held the same way, 30 s from its request, and refused
for nothing (#279). No step of a current build reports
`execution_clock_behind` any more; Hagency Desktop still explains it when
an older build reports it.

A lease on the computer ends when the server's lease ends. The local session
that authorizes a request bounds that request, never the run it belongs to.

### 6. Readers before writers

A longer end is first accepted by every reader (validators, stored-row checks,
the computer's store and the Agent process), and only then issued. The
operator's switch is the authorization window itself: lowering it shortens
nothing that was already given (rule 2) and takes effect as each session is
next renewed.

A window longer than 30 seconds is issued the same way: only to a client that
has said it can hold one. A client says so by asking for the window with the
request header `x-hagency-authorization-window-v2-ms` when it presents its
proof (`sessions/pasion` and `sessions/current/renew`). Its value is the
milliseconds asked for, and the window granted is that, at least 30 s and at
most the host's `authorization_window_ms`. By sending it, a client declares
that it shares one local session per server session, so a longer window
costs it nothing; a client that makes one local session per call is the one
that failure 2 above describes. The header that the first clients sent,
`x-hagency-authorization-window-ms`, is still accepted and gives 30 s
whatever it asks. When both are sent, the second header decides; a second
header whose value cannot be read gives 30 s, also beside a readable first
one. A client that can use a longer window sends both, so that a server from
before the second header grants it the window too.

So a computer that sends only the first header runs at 30 s, whatever window
is configured. That is Hagency Desktop 0.5.0-rc.19, which makes one local
session per call, and it is also every build that could use a longer window
but does not yet send the second header. Such a build returns to the longer
window at its first proof after it sends the second header.

The re-offer of rule 3 follows the same order. A computer says that it takes
a message back with `reoffers` on its demand start, poll, recover and block
requests. A release that reads the field and acts on nothing in it goes into
service first. It stores and compares a start that carries the field exactly
as it was sent, so the two releases answer a start again the same way, and a
start without it keeps the bytes it always had. The release that acts on it
goes back only to that release or a later one, and it has a switch of its
own (see "Bringing the re-offer into service, and back").

## Every time limit on the path of a pooled message

"Window" is the session's authorization window; "session end" is
`min(access token expiry, time of proof + window)`.

| Limit | Value | Kind | Set by |
|---|---|---|---|
| Access token life | the identity service's choice | — | identity service |
| Authorization window | 30 s by default; up to 120 s when `authorization_window_ms` is configured and the client asks with `x-hagency-authorization-window-v2-ms`. The first header, `x-hagency-authorization-window-ms`, gives 30 s whatever it asks (rule 6) | held | host configuration and the client's request |
| Session end | see above; only grows | held | server |
| Agent execution lease | `least(session end, now + asked length)`; a length outside 1 s to the host's `max_lease_ms` (120 s unless configured lower) is refused | held | server, from the client's request |
| Activity lease of a working process | for a session whose client follows its window (it sends `x-hagency-activity-window: session` when it presents its proof): `least(session end, now + window)`, and a renewal never ends before the lease it renews. The window is the one that proof was granted, so a client that does not ask with `x-hagency-authorization-window-v2-ms` follows 30 s (rule 6). For a session that follows none (an older client, which refuses a longer lease): `least(session end, now + 30 s)`. Never past the pool reservation it runs under | held | server |
| Start window of a start command | 30 s from issue, or the end of the reservation it runs under when that is sooner (so also the challenge that checks an Agent's Matrix membership) | offered | server |
| Ticket for one exchange about a process | 30 s; the ticket that lets a process report ready also ends with its command's start window | offered | server |
| A command, challenge or grant handed out by a poll | not handed out again for 30 s or until the session's end, whichever is sooner (the hand-outs of allocation and parent commands and of replies use the plain 30 s), then handed out again until it is answered | offered | server |
| Renewal of an Agent execution lease | every 5 s, or after half of what is left when that is sooner | — | computer |
| Renewal of an activity lease | 10 s after its grant, no later than 20 s before its end and no sooner than 5 s after its grant, and a lease of 20 s or less half-way through, by every driver (Hagency Desktop #243, #251). Before a turn's start, every driver renews it first when that renewal is due or falls due within the start's asks, 8 s, as no renewal may replace the lease between the start and its call (#278): a lease of 30 s, cut to a session end 25 to 30 s ahead and renewed 5 s after its grant or half-way through, leaves those asks 5 to 10 s, two to four asks. Hagency Desktop 0.5.0-rc.19 renews it when 20 s or less of it are left (its Claude driver: when 15 s are left), which for a 30 s lease is 10 s after its grant; it takes no longer lease | — | computer |
| Token refresh | as soon as a proof has lost 10 s of the window, at most once a minute for that reason; and always when a proof has 20 s or less left | — | computer |
| Local session of the daemon | 60 s, reused while 30 s are left, at most 16 at a time | bounds a request | computer |
| Grace before a silent process is given up | 180 s after the end of its last lease or start window, or after its last recorded step when that is later. The server gives such processes up in the background and in its computer's attempt polls; in both, one it cannot give up is logged and does not hold back the others | recovery | server |
| How long a message waits for its computer after its process stopped without its turn (its attempt never reported a process, or its start said that the computer takes messages back) | 180 s after that grace ends for its first process, or after the computer first asked for its retry when that is later; one wait for both cases, counted once per message, so later attempts do not extend it, and an attempt started before then that ends without its turn ends the message at once. Then it ends as never started (`never_started`), or by its wait (`retry_lapsed`) when its start said that the computer takes messages back, and the next message is offered (rule 3) | recovery | server |
| A tool request waiting for its sender's answer | as long as the computer asks, 120 s at most | bounds a request | computer, capped by the server |
| A worker's declaration of what it can run | trusted for 300 s | — | server |
| A reservation for one encryption exchange | 15 s, of which 12 s are for the exchange | offered | server |
| A waiting message at the turn of a pool's period | ended as expired (`event_expired`): a message is answered in the period it arrived in. One blocked on allowance ends the same way. One blocked on usage has ended already, with or without an applied budget (rule 3); from the turn on, its sender can send it again. The status reads this end when it is read, one claim window (30 s) after the turn, whether or not a poll has recorded it (none records it for a blocked message: no poll offers it again). Work given to a process that had not begun it is given up at the first step of that process after the turn that could begin it, its work poll, a start or a renewal of its activity lease, and reads as expired too (rule 3) | recovery | server |
| Attempts for one message | the first and at most 3 more | recovery | server |
| How long a message waits for an Agent | 24 h, fixed (not `queue.event_ttl_ms`, which is for an owner's own Agents), read like the period's end: the status shows the message as expired one claim window (30 s) after its time is over, whether or not a poll has recorded it. A message blocked on usage does not wait (rule 3). An encrypted message never admitted is listed as expired after its 24 hours, or once its Agent's period has turned, while its record is kept, seven days, and its owner's computer, reading it then, admits it so: it never runs (rule 3). Work given to a process that never began it is given up at the first step of that process after its message's 24 hours that could begin it, its work poll, a start or a renewal of its activity lease, and the message reads as expired (rule 3). A message taken back keeps its 24 hours, counted from its arrival, also for the work the process of its retry is given | recovery | server |

What must stay ordered:

| Must hold | Why | Where it is enforced |
|---|---|---|
| 30 s ≤ window ≤ 120 s | shorter loses Agents on a busy computer; longer delays noticing a revocation | a host configuration outside the range is refused |
| `max_lease_ms` ≥ window | an Agent execution lease shorter than the window gives away the tolerance the window bought | not enforced; both default so that it holds |
| access token life > window | otherwise a full proof never exists | the server only sees each token's expiry and cuts the session to it; the computer's refresh rule keeps the lead near the window |
| A held lease is renewed while at least two more renewals fit before its end | two lost renewals in a row must not lose a lease | the Agent execution lease is renewed every 5 s, which meets it under every window. The activity lease meets it only under a longer window. A request from the computer is given up after 15 s, so a renewal that hangs that long, with the 2 s before it is asked again, uses 17 s of the lease: a 30 s lease renewed 10 s after its grant has 3 s for one more try. A lease as long as a 120 s window (issued by this server to a client that follows its window), renewed 10 s after its grant (Hagency Desktop #243, #251), has room for about six tries. Hagency Desktop 0.5.0-rc.19's Claude driver renews when 15 s are left, which leaves none |
| claim window ≤ window | an offer must not outlive what it would become | the server's `CLAIM_WINDOW_MS` (30 s) names the claim window, and the server is not built when it is longer than the default window, the smallest a host grants. The database holds several records to the same 30 s (see below) |

Clocks that are not part of this design, because no computer's authority
depends on them: the server's own worker leases (among them the 30-second
lease its send loop takes to post an answer to the room), the freshness of
Matrix membership facts (30 s), the retention of configuration reports and of
renewal offers (7 days).

## State of the implementation

| Rule | State |
|---|---|
| 2. A session's end only grows; fencing only on withdrawal | implemented (migration `2026-11-26-000155`) |
| 1. Held follows the window | implemented. The session and Agent execution leases do. The server issues an activity lease as long as the window to a session that follows it, and Hagency Desktop asks for one, holds it to its end and renews it 10 s after its grant (#243, #251). Hagency Desktop 0.5.0-rc.19 follows none, so its activity leases are 30 s |
| 6. A window over 30 s only for a client that says it can hold one | implemented: granted only through `x-hagency-authorization-window-v2-ms`; the first header gives 30 s |
| 1. Offered keeps 30 s | holds today for every start command, ticket and poll |
| 3. A start that was never claimed is tried again | implemented (demand retries, `shared-demand-retry-v1`). A message whose computer does not report on such a start in time ends as never started (see the table of time limits) |
| 3. A process that ended before the turn began is tried again | implemented on the server (migration `2026-12-01-000169`, `shared-demand-retry-v2`), off unless the operator sets `enable_shared_demand_reoffers`, for a computer that says, in each demand start and read, that it takes messages back (`reoffers`): the message is a waiting message again at the fence, a retry is opened by the evidence that the process stopped, a message whose computer does not come back for it ends after the same one bound as a start that never reported a process, counted from its first process (`retry_lapsed`), and while a process holds a message before its turn the next one is not offered. A message its sender recorded as sent again to the Agent is not taken back or retried, and one taken back before the record ends (`retry_not_requested`). A computer says it from Hagency Desktop #249 on, the Desktop half of this change; an earlier daemon does not, and for it the message ends as before |
| 3. A message that ended without a turn can be sent again | implemented. Every message that ended without a turn (one given to a process that never began it, one that was stopped while it waited, one that arrived while the Agent was stopped, one that waited out its 24 hours or its period, one whose start failed for good, also for an Agent with an applied budget, one taken back that then ended, one whose computer did not report on its start in time, and one blocked on usage) says whether its reader can send it again (`canSendAgain`: the reader sent it, a copy could run, the Agent can serve a new message, and the row names it; see rule 3), which record ended it (`endReason`, present only then: for example `never_started`, `explicit_stop`, `event_expired` (also for one blocked on allowance once its time was over), `head_changed`, `retry_not_requested`, `retry_exhausted`, `budget_applied`, `assignment_authority_changed` (its Agent's executor ledger was replaced while it waited), `usage_unrepresentable` or, for one whose computer takes messages back, `retry_lapsed`; the list is under `endReason` above), and, to its sender only, why it is not offered when no reservation of its Agent is left, its allowance, or nothing but its Agent stands in the way (`notOfferedBecause`: `agent_retired`, `allowance_spent`, `allowance_spent_no_period`, `agent_stopped`, `agent_unavailable` or `agent_unnamed`). The row of an encrypted message that was never admitted says only what it would say if the message is about its Agent (`addressing`, `ifMentioned`, `canSendAgainIfMentioned`; rule 3), also of one that arrived while its Agent was stopped or waited to be started, or whose Agent was stopped while it waited (migration `2026-11-30-000165`). A message that ended without a turn, and that its sender has recorded as sent again to an Agent, says so to them (`sentAgain`) and is offered no more for that Agent (migration `2026-11-30-000166`; the record is kept without end). A row whose outcome is unknown says whether its reader may review the Agent's original task records (`viewerCanReview`). The status lists the reader's 16 newest messages, each with every Agent's row, and besides them the 16 newest of those whose rows are all encrypted messages no computer may ever read (rule 3). Hagency Desktop names the Agent in the room from the row's `agentMxid` and offers the sender "Send again" where `canSendAgain` is true |
| 4. Three classes of failure on the computer | implemented in Hagency Desktop (#242, #247; an owned Agent's steps and the session's renewal: #246) |
| 5. A lease ends when the server's lease ends | implemented in Hagency Desktop: the Agent execution lease and the activity lease (#243, #251, #246) |
| 5. The wall clock only ends a lease early | implemented in Hagency Desktop: for a ticket, a start window and every command of a managed Agent (#268, #271); the activity lease (#243, #251); the Agent execution lease, a reply's authorization and the session's proof, each of which is held to 30 s from its request when it comes without the server's time, rather than refused (#246, #279; rule 5), while every renewal asks for the longer window (Hagency Desktop #291); the server carries its time in the body of the grant, the renewal and `identity` (`observedAtMs`, on the process clock that counts the session's end; server #126), and Hagency Desktop #291 reads it in place of the date. Two commands still wait for the computer's clock to reach a period's start, and the coordinator protocol's approvals and top-ups are still refused while issued ahead of it (rule 5). Hagency Desktop 0.5.0-rc.19 refuses a proof without a date that reads longer than 31 s, and an activity lease that reads longer than allowed by its wall clock |

## What this design does not do

Each of these is a bound that was looked at and left, with its reason.

- **A lapsed lease is not revived.** A process whose activity lease ran out is
  fenced, and its queue is kept for the grace. Letting the same process renew
  late was considered and refused: how long silence is tolerated is the
  window, and a second tolerance beside it would be a second mechanism with
  its own state on both sides; a turn in flight cannot be suspended, only
  ended; and a renewal that cannot observe Matrix is "no answer" on the
  computer (rule 4), asked again until the lease ends. So a stall of the
  server's Matrix observation, or of the path between computer and server,
  that outlasts the lead a lease had when the stall began ends the pooled
  processes it covers. That lead is the window less about 10 s: a lease
  that follows the window (#97, for a client that sends
  `x-hagency-activity-window: session`) and is renewed when it has lost
  10 s (Hagency Desktop #243, #251) has about 20 s under the default
  window of 30 s and about 110 s under a 120 s window. A computer that does
  not follow its window (Hagency Desktop 0.5.0-rc.19) holds an activity
  lease of `least(session end, now + 30 s)` and renews it when 20 s or
  less of it are left, so its lead is about 20 s under every window; a
  runtime that renews later has less.
  What such a process had been given and not begun is rule 3's subject.
- **An Agent with an applied budget has no further attempts.** Its protocol
  has no retry: a start that fails ends the message. Its status says so and
  its sender can send it again, as for every other message that ended
  without a turn. A message that the earlier protocol had started when the
  budget was applied ends the same way (`head_changed`, with the `endReason`
  `budget_applied`), and one that it had
  already ended keeps that end: the budget's queue can take neither up, and
  offers the next message instead of waiting behind it. A message that the
  earlier protocol had given to a process, which had not begun it, does not
  begin either, whether it came by direct routing or through a v2 binding:
  that process's next work poll ends it without a turn (`cancelled`, which
  the status reads as `never_started`, as for work given to a process that
  never began it), and an acknowledgement or a start of it is refused
  (`shared_work_definitively_not_started`). A released Hagency Desktop, up
  to 0.5.0-rc.19, ends its run on that refusal as on any refused step of a
  run: it stops the process, reports the stop, and asks for nothing of that
  run again. Only the budget's process is
  held to the budget's head and ceiling. Work that had begun is left alone:
  its end is unknown, and it is never run again.
- **A block on usage is not settled.** A message that the computer blocked
  on usage ends at once, with or without an applied budget (rule 3): the
  computer cannot account for the Agent's earlier calls and keeps that until
  the period turns, for an Agent without periods for good. Only a way for
  the computer to settle such calls would let a later message run, and that
  is a change of its accounting, not of a time limit.
- **The claim window is one constant with one exception.** The tickets about
  a pooled process, and the lease of the ticket for its work's result, are
  ended by a helper that still spells out 30 s instead of naming the
  constant. The activity lease does not go through that helper: it follows
  the window (see the table above). The database holds the start window of
  a runtime command and of a pooled process's command, and the tickets
  about a process, a budget and a settlement, to 30 s as well (migrations
  `2026-11-19-000114`, `000115`, `000118`, `000122` and `000124`): a
  longer claim window needs a migration too.

## Bringing a change of the window into service

The order matters, because the parts were released at different times.

1. **The server first.** A server without migration `2026-11-26-000155`
   fences every pool Agent of a computer whose session end becomes smaller.
   On such a server the window must not be lowered, and a computer must not
   be moved back to a client that asks for a shorter one, while pool Agents
   exist. With the migration, lowering the window withdraws nothing.

   The server must also be one that grants a longer window only through the
   second header (rule 6). An earlier server grants it through the first
   header too, and so to Hagency Desktop 0.5.0-rc.19, which makes one local
   session per call and can then refuse its own calls (failure 2).
2. **Then the computers.** A window above 30 s is safe only for computers
   whose daemon shares one local session among its calls, and such a daemon
   says so with the second header. Every other computer keeps working at
   30 s: the server does not grant it a longer window, whatever is
   configured. That includes a build that shares its local session but sends
   only the first header; it runs at 30 s until it sends the second.
3. **Then raise the window.** It takes effect as each session is next
   renewed, for the computers that send the second header. Such a computer
   reads a proof with a longer window only by the server's time in the
   answer: in its body (server #126), which Hagency Desktop reads since
   Hagency Desktop #291, or its `Date` header (rule 5). A server that puts
   the time in the body can be put in service at any time before this
   step: a build that does not read it ignores it. A proxy in front of the
   server that drops or rewrites `Date`, or adds an `Age`, leaves an older
   build without the server's time; one from Hagency Desktop #279 up to the
   build before Hagency Desktop #291 that was granted a longer end with a
   date can then hold no proof after a sleep or a restart until an answer
   carries the date again (rule 5). Check the proxy first, and do not raise
   the window behind such a proxy while computers run those builds.

The rows of encrypted messages that were never admitted have an order of
their own. A server from the main branch that has migration
`2026-11-29-000162` but not server #121 lists such a message with
`canSendAgain` on its own row, as if it were the Agent's, and a Hagency
Desktop that reads `addressing` shows and offers it for every Agent of the
room. Bring a server from before `000162` straight to #121 or a later
release, never to one in between while such a Desktop is in use.

Going back:

- Diesel reverts the newest migration first: to undo an older migration,
  undo the newer ones first. The re-offer's migration `2026-12-01-000169`
  (below) is newer than every one here, `2026-11-30-000164`,
  `2026-11-30-000165` and `2026-11-30-000166` included, and touches nothing
  of theirs, nor they of it. Going back from it takes its own down step
  alone, which gives the schema without it. A test applies and reverts the
  four in version order, and in the order of a database that ran the draft
  below first, and compares the schemas
  (`shared_demand_reoffer_migration_goes_back_alone_and_keeps_given_back_work_unstarted`).
- A database that ran an earlier draft of the re-offer, numbered
  `2026-11-28-000161` or `2026-11-29-000163`, lists that version with no
  migration behind it. Going forward, `000169` makes the draft's changes
  again over them, to the same schema. Going back, Diesel stops at that
  version. The draft made the changes that `000169` makes again and whose
  down step undoes them, so once that down step has run, delete the
  draft's rows by hand (`DELETE FROM public.__diesel_schema_migrations
  WHERE version IN ('20261128000161', '20261129000163');`) and go on.
- Lowering the window again is safe once step 1 is done, except behind a
  proxy that drops the date in front of a server from before #126, which
  then gives a computer no time to read a proof with. There, every computer
  that renews while its session keeps an end longer than the window the
  server now grants, not only one that restarts or wakes, holds each proof
  to the first one's 30 s, and from there on to where the first one placed
  the session's end, up to the difference (about 90 s from 120 s down to 30
  s) before the server's; each later renewal moves that end on only as far
  as the server moves its own, so the difference stays. Such a computer
  holds no proof from about 30 s after that renewal until an answer carries
  the server's time, or until it sleeps or restarts once that end has
  passed, however long it keeps running: its own Agents stop as not
  authorized, pooled turns that are running lose their leases and are fenced
  for good, and nothing new starts (Hagency Desktop's ADR 0016, Known
  bounds). Behind such a proxy, lower the window of such a server only while
  no computer of an owner it serves hosts Agents.
- Moving the server back to an older binary is safe for what it reads: the
  older binary reads everything a newer one wrote, because an offer never
  exceeds 30 seconds. A binary from before the second header (rule 6),
  though, grants a longer window through the first header, so to Hagency
  Desktop 0.5.0-rc.19 too. While a computer may run that release, lower the
  window to 30 s before moving the server back so far. A binary from before
  #126 takes the server's time out of the answers' bodies: behind a proxy
  that drops the date, Hagency Desktop #291 then holds each proof to 30 s
  from its request (rule 5), and loses no proof for it, because it asks for
  the longer window at every renewal, while no session keeps an end longer
  than the window the server grants. So after lowering the window, wait one
  old window (the longer one) before moving the server back before #126:
  until then a session can keep such an end, and a computer that renews
  against it is without a proof until an answer carries the server's time,
  or until it sleeps or restarts once that end has passed, as above.
- Run the down migrations of #97, `2026-11-26-000154` and the identity
  migration `2026-11-26-000002`, only once the server runs a binary from
  before #97 again. A server with #97 writes what they take away: the first
  lease's row from epoch 0, which the down migration of `000154` refuses
  again, and the window a session follows (`sessions.activity_window_ms`),
  the column that the down migration of `000002` drops. While such a server
  still serves, either down migration makes every first activity lease
  fail, and the second also every renewal of a lease, every sign-in and
  every renewal of a session.
- Diesel reaches the down migration of `000154` only after those of the
  later domain migrations, and the one of `2026-11-26-000155` must not run
  while pool Agents exist (below). To undo `000154` alone, run its
  `down.sql` by hand and then delete its row from
  `public.__diesel_schema_migrations` (`version='20261126000154'`), in one
  transaction. That is sound: it only puts back the CHECK constraint on the
  epochs of activity renewal rows, which no later migration reads or
  changes. A server that has `000154` applies it again when it next starts.
- Do not run the down migration of `2026-11-26-000155` while pool Agents
  exist: it puts back the rule that fences on a smaller end.
- The down migration of `2026-11-26-000156` removes the rules that write
  fence records and keeps the records (`management_agent_fences` and
  `management_shared_runtime_fences`); a fence made while it is down leaves
  none. Its up step can run again over the kept records and puts the rules
  back.
- The down migration of `2026-11-27-000158` puts back the reservation's
  record rule of `000156` and keeps every record; a fence made while it is
  down leaves a record without `source` and without the times that had
  ended. A server that names its fences runs on such a database unchanged:
  the earlier rule does not read the name. Its up step can run again.
- The down migration of `2026-11-28-000160` puts back the record rules of
  `000158` (for a reservation) and `000156` (for a process): a record that
  cannot be written is again dropped without the warning. The fences and
  the records are unchanged, and its up step can run again.
- The down migration of `2026-11-29-000162` removes the rule by which a
  fence ends the messages that wait for its reservation, and puts back the
  reservation's record rule of `000160`, which drops without a warning an
  end of the reservation's time it cannot read. A message it ended stays
  ended, and so does one that holds the budget queue's end. While it is
  down, a fence leaves the messages that wait for its reservation pending in
  the database: this release's status still reads them as ended at once,
  and an older one as waiting until their 24 hours are over. Its up step
  ends such messages, gives a message the budget queue ended that end
  rather than the fence's, and can run again. Its text was changed once
  after it was merged (server #120), in server #121: it copies onto a waiting message only
  the ends the budget queue writes (`expired`, `head_changed`). A database
  that ran the first text ran it where no other end existed, so both texts
  changed the same rows there; on one with any other end, the first text
  stopped and changed nothing. Work given up at the end of
  its message's 24 hours stays cancelled, and its records
  (`management_shared_work_expiries`) are kept; an older binary neither
  reads nor writes them, and reads such a message as cancelled. An older
  binary deletes the records of encrypted messages after 24 hours, as it
  always did, and lists only those that still wait. It also does not give
  up work that a process accepted and never began. Its budget queue records
  the end it gives a message in its own record only, so a later end
  rewrites the message's: this release's status reads the queue's end all
  the same.
- The down migration of `2026-11-30-000164` puts back the rule of `000162`
  for the records of work given up, under which only work given up after its
  message's 24 hours is recorded, and drops the column that names a record's
  cause (`cause`, `day` or `period`). Every record is kept, and one of work
  given up at the turn of its period still reads as expired. Run it only
  once the server runs a binary from before `000164` again: this release
  names the cause of every record it writes, and a work poll, start or
  renewal of an activity lease that gives work up fails without the column.
  An older binary runs on a database that has `000164` as well: it records
  only work given up after 24 hours, which its rule names `day`. While it
  runs, work given up at the turn of a period has no record, and its message
  reads as never started (`never_started`). The up step can run again, and
  names `day` every record that the down step kept.
- The down migration of `2026-11-30-000165` drops what a candidate records
  of the run control its message arrived under, and keeps the candidates.
  Run it only once the server runs a binary from before `000165` again:
  this release writes both columns with every candidate. An older binary
  runs on a database that has `000165`: it makes candidates only for an
  Agent that runs, writes neither column, lists a candidate kept for a
  stopped Agent as waiting, and its owner's computer admits one once the
  Agent runs as begun before its run (`before_running_intent`). Its up step
  can run again.
- The down migration of `2026-11-30-000166` drops the records of messages
  sent again. Run it only once the server runs a binary from before
  `000166`: such a binary neither makes nor reads them, and its status
  offers such a message to its sender again until a device of theirs has
  loaded the copy. Its up step can run again.
- The release that reads an encrypted message's end at its Agent's period
  turn adds no migration, and going back from it undoes nothing in the
  database. The binary before it reads such a message as waiting until its
  24 hours are over, counts a message that no computer may read among the
  16, lists a candidate past its seven days until a later encrypted
  message deletes it, shows `sentAgain` on a message that still waits, and
  writes `explicit_stop` at a stop over an end of time that no poll had
  recorded yet.
- The release that records, at a stop or a poll, the end an applied budget
  gives a message v2 started adds no migration either; the records it
  writes are those the budget poll writes. The binary before it writes
  `explicit_stop` at a stop over that end when no budget poll has recorded
  it yet, lets a stop over an Agent whose calendar cannot be read go by
  without a log line, and fails the whole status of a room in which such an
  Agent has a message listed.
- The release in which the time bound and a computer's block record the ends
  a poll would record first, and in which an Agent whose calendar cannot be
  read fails no read, nor a poll of another Agent, adds no migration either.
  The binary before it lets the time bound or a block turn an end the status
  already read into its own (`head_changed`, or the block's reason). For an
  Agent whose calendar cannot be read, it fails the intake of a message to
  it, its intake page and every demand poll of its computer, so that the
  other Agents of that computer are offered nothing.
- The release in which the budget queue's block and the time bound in that
  queue keep the end the status already reads adds no migration either. The
  binary before it lets a block in the budget's queue turn a message whose
  period was over into `usage_unrepresentable` (one whose 24 hours were over
  it refuses, with a database error rather than as no longer current), and
  the time bound turn the end the status works out for a message blocked on
  allowance (its time or period over, its room binding gone, its Agent
  stopped, its reservation fenced) into `head_changed`.
- The release in which whether a reservation stands is read without the
  calendar of its pool grant, and in which a computer reads as ended a
  message of the budget's queue that the time bound left with an end only
  the status works out, adds no migration either. For a pool Agent whose
  calendar cannot be read, the binary before it fails the status of every
  room in which the Agent has a message listed, the intake of every message
  to the rooms it is in (so that the other Agents of such a room may take in
  none), the reads of its run control, its computer's encrypted intake and
  its room allowance notices. And it leaves such a message as
  `start_committed` to its computer for good once the time bound has stopped
  its process, so that the computer sends its start again on every walk, and
  is answered with the stopped command.
- The release in which the demand poll passes over an Agent whose pool grant
  no longer reads its period (the rules of its zone changed) adds no
  migration either, nor does the one in which such an Agent holds back no
  poll of its computer. The binary before it offers that Agent's oldest
  message to its computer, and then refuses its start
  (`invalid_resource_grant_calendar`). For an Agent whose calendar cannot be
  read, it validates every command a poll delivers in full, its fence
  included: once the Agent's fence is queued, every executor command poll
  of its computer fails, and the runtime and attempt polls fail at its
  process, so that the computer, which keeps its place in a poll that
  fails, is delivered no later command of that kind.
- The release in which the Matrix poll passes over such an Agent too, and
  the runtime poll validates a reserve command before it reads whether the
  reservation stands, adds no migration either. The binary before it fails
  every Matrix poll of a computer that reaches such an Agent's check of its
  room membership, so that the other Agents after it on that computer are
  not checked, and every runtime poll of a computer on which such an Agent
  is due its first process, for at most 30 seconds.
- The release in which a computer reads as ended (`expired`) a message of
  the budget's queue that v2 blocked on allowance, that the queue offered,
  that no start took and that has an end only the status works out, adds no
  migration either. The binary before it reads such a message as `offered`
  for good, so that a start its computer saved for it holds the Agent's
  place in that queue.
- A message that the wait for its computer ended (rule 3) is ended by an
  ordinary block (`head_changed`, whose cause `never_started` or
  `retry_lapsed` is its payload), and a message that a replaced ledger ended is blocked as one
  that arrived after it. An older binary reads both as ended; it waits
  again up to a message's 24 hours for a computer that does not report.
- Migration `2026-11-26-000154`, which comes with activity leases that follow
  the window (#97), has a lower number than `000155` and `000156`. A
  database that already has those applies it out of version order, because
  the server applies every migration it has not recorded, whatever its
  number. That is harmless: it only replaces the CHECK constraint on the
  epochs of activity renewal rows, which neither later migration reads or
  changes.
- This release acts on `reoffers` (rule 3): "Bringing the re-offer into
  service, and back" below has its order and its way back.

## Bringing the re-offer into service, and back

Rule 3's re-offer has its own switch, `enable_shared_demand_reoffers` in the
host's management configuration. It is off by default, and it takes effect
only together with demand retries (`shared-demand-retry-v1`), which keep
their own switches and keep working when it is off. While it is on,
discovery lists `shared-demand-retry-v2`, and a computer says `reoffers`
only while discovery lists it. The service also sets the database session
setting `hagency.shared_demand_reoffers` in every transaction of its agent
domain store; the database
takes a message back only when that setting is `on`, so a binary that does
not set it (an older release) takes nothing back.

In order:

1. **A server that reads `reoffers` first** (rule 6): a release from before
   it refuses every demand request that carries the field.
2. **Then this release, with the switch off.** It behaves as the reader,
   except that it opens a retry only where the retry's start would be
   accepted, and the fence records say more (the operations guide).
3. **Then switch it on.** Computers that support it start saying `reoffers`
   as they next read discovery.

Going back:

1. **Switch it off** (and restart the service). Nothing more is taken back:
   a stop on the retry route is refused as for a start that did not say
   `reoffers`, and the computer reports it on the plain route. A message
   that was already taken back still ends visibly: at its bound
   (`retry_lapsed`), or earlier when its computer reads it without
   `reoffers` (`reoffer_unsupported`), or at the computer's next demand
   poll when the stop that gave it back came on the plain route and no
   retry was asked for (`retry_not_requested`). A retry that was already
   opened may still be started; if that process also ends before its turn, the
   message ends as for any start, as before.
2. **Let those answers settle**: until no message still waits for its
   computer after its process stopped (rule 3): one taken back, one whose
   process said that its computer takes messages back and stopped before
   it was given the message, and one whose attempt never reported a
   process. Each one ends by its one bound (the table above), on or off,
   so this takes minutes; the operations guide's query counts them by the
   bound's own condition. An older binary would end at once a message whose
   process had reported (one taken back among them) and for which no retry
   was opened yet, without the retry its computer may still ask for; one older than migration
   `2026-11-28-000160` would also wait for the evidence of a start that
   never reported a process until the message's own time ends.
3. **Then move the binary back**, to the reader release (rule 6) or a later
   one. Going further back needs every start that said `reoffers` finished
   first: a computer sends a saved start again with its original bytes, a
   retry's start included. A release before the reader refuses such a start
   as a malformed request (`invalid_management_payload`) and records
   nothing, and Hagency Desktop (#249) ends nothing on that refusal: it
   sends the same bytes again at each pass, and the server keeps offering
   the message as the Agent's oldest. So the cost of going back too early
   is the Agent's queue: it holds behind that message until the message's
   24 hours are over or the Agent is stopped, and no later message of the
   Agent runs meanwhile. The messages after it are then offered, and their
   starts do not carry `reoffers`, as that server does not list it.
4. **The down migration of `2026-12-01-000169` later, if at all.** It
   removes the trigger that takes messages back, puts the four guards it
   relaxed back as they were, keeps the guard on work starts refusing work
   that was taken back (it reads the kept record), and puts back
   the fence record of `2026-11-28-000160` (its warning included) without
   the release counts and the stop source. It keeps the record of what was taken back
   (`management_shared_demand_released_bindings`), that table's guards, and
   the functions `shared_work_never_began()`, `shared_start_reoffers()`,
   `shared_agent_serves()`, `shared_agent_budget_applied()` and
   `shared_release_terms()`, which that
   table's guards use (and this release's chat status). Run it only after
   the binary went back: this release applies the migration again when it
   next starts. Without the down migration, an older binary takes nothing
   back, because it does not set the session setting.
