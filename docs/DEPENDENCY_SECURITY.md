# Dependency security review

The 2026-10-30 hardening updates Rustls, WebPKI, root certificates, ctutils,
pulldown-cmark, webpage, Tokio and the embedded Pasion/OpenDAL graph. Palpo and
Pasion use reviewed upstream commits explicitly pinned in the manifest and Cargo.lock.
The host OpenTelemetry version follows the embedded Pasion version.

The 2026-11-18 integration pins Palpo at `36d5ab61` and Pasion at
`22d3109c` to use Salvo 1.2.1 throughout the embedded server. Pasion includes
the upstream JOSE and keystore migration. Cargo.lock now contains rsa 0.10.0
and crypto-bigint 0.7.11, and the previous RSA and crypto-bigint advisories
no longer appear in the full lockfile audit. That revision also removed
async-std, unsafe-libyaml and smartstring.

The 2026-11-20 update pins Palpo 0.6.0 at `3e036e82` and Pasion 1.8.0 at
`591aa3b5`. Pasion's reviewed JOSE change uses Jiff for claim time checks and
retains integer epoch seconds on the wire. Pasion now uses the crates.io Lettre
release. Its optional async-std dependency appears in Cargo.lock, while the
server uses Tokio for email.

The November 20 audit reported zero vulnerability records and five maintenance warnings
covering paste, pin-utils, chrono, chrono-tz and async-std. That review expired on 2026-11-29. The original review started with 14
vulnerability records.

The 2026-11-23 update pins [Pasion #190](https://github.com/meldry-com/pasion/pull/190)
at `596596d2`. Its JOSE and keystore source trees match the previously reviewed
revision. The server resolves ruma-identifiers-validation 0.14.1 through
ruma-common 0.21.0, plus url 2.5.9 and cookie 0.18.3. These releases address
RUSTSEC-2026-0588, RUSTSEC-2026-0589, RUSTSEC-2026-0592 and RUSTSEC-2026-0594.

The subsequent [Palpo #700](https://github.com/palpo-im/palpo/pull/700) update
pins the embedded server and core to `3d44c435`. Matrix token introspection
now surfaces issuer outages as gateway or service errors. An inactive or expired
token still returns HTTP 401.

The subsequent [Palpo #701](https://github.com/palpo-im/palpo/pull/701) and
[Palpo #703](https://github.com/palpo-im/palpo/pull/703) update pins the embedded
server and core to `51e48a89`. Sliding sync now sends an accepted invitation as a
new joined room, and the targets of the membership events in a room's timeline as
lazily loaded members. No dependency of the embedded server changed.

The subsequent [Palpo #704](https://github.com/palpo-im/palpo/pull/704) and
[Palpo #705](https://github.com/palpo-im/palpo/pull/705) update pins the embedded
server and core to `216c13c3`. Sliding sync now sends a room by the user's
membership of it: a room subscription no longer serves a room to a user who has
no part in it, and a user who has left or knocks gets no room state. The summary
of a thread is now put together for the user who reads the thread's first event,
and holds the latest reply only for a user who may see that reply. No dependency
of the embedded server changed.

The subsequent [Palpo #706](https://github.com/palpo-im/palpo/pull/706) update pins
the embedded server and core to `50511ee0`. It adds the server option
`invite_state_member_limit`: with a value above zero, an invitation of one of this
server's users also names the room's joined and invited members, up to that
number. With the default of zero nothing changes. Knocks and invitations of users
on other servers are not changed. No dependency of the embedded server changed.

The 2026-12-10 update pins [Pasion #202](https://github.com/meldry-com/pasion/pull/202)
at `e2bf2406`. It includes the GitCode token response fix and the URL prefix
fixes for upstream sign-in. The reviewed JOSE changes migrate claim checks
from Jiff to time while retaining integer epoch seconds and the five-minute
default leeway. The keystore source is unchanged.

The 2026-12-18 integration updates Pasion to `76ec42b8` and Palpo to
`2e378db3` (upstream main after the Salvo 2.0.0-rc.2 upgrade). Pasion's JOSE
and keystore trees are identical to the previous reviewed revision. The Palpo
update includes stricter identifier validation, a common registration policy
and delegated identity caching. The embedded host continues to configure
delegated introspection with a zero cache TTL and invalidates the local
appservice registration cache after directly modifying its registration.
The complete lockfile audit reports zero vulnerability records and the same
five informational warnings with unchanged advisory fingerprints. The review
dispositions and expiration date are unchanged.

The follow-up pins [Pasion #246](https://github.com/meldry-com/pasion/pull/246)
at `90b799c2` and [Palpo #843](https://github.com/palpo-im/palpo/pull/843) at
[its merge commit](https://github.com/palpo-im/palpo/commit/a745a0baf420f7469c8c37df3123b4354b34a33a). Both use Salvo 2.0.0-rc.3 alongside the host. Pasion now uses Jiff
for timestamps and signed durations, keeps runtime timeouts on
`std::time::Duration`, and converts timestamps at the Isochron boundary.
JOSE NumericDate values remain integer seconds. Fractional timestamps before
the Unix epoch now round down to the containing second. The audit still
reports zero unresolved vulnerabilities and the same five informational warnings.

The server, Agent service and frontend now use Jiff directly. The Agent
service uses the bundled IANA database for calendar boundaries. Removing
`chrono-tz` leaves four informational warnings and zero unresolved
vulnerability records. The existing review expiration is unchanged.

The [Palpo #859](https://github.com/palpo-im/palpo/pull/859) update pins
Palpo and Palpo Core at `18d8e9ed`. Palpo now uses Jiff for UTC timestamps
and formatting. The server still depends on `chrono` through `cedar-policy-core`.

## Automated review policy

`python3 scripts/audit-dependencies.py` runs cargo-audit against a fresh RustSec
database, preserves its complete JSON result, and compares every vulnerability
and informational warning with `security/dependency-policy.json`. It rejects:

- New advisory IDs, finding kinds, packages or affected versions.
- Changed advisory content, affected operations or patched/unaffected ranges,
  even when the advisory ID and locked version are unchanged. Version 2 policy
  records pin a SHA-256 of the reviewed advisory, version ranges and affected
  metadata; updating that fingerprint requires re-review, not automatic renewal.
- Changes to the reviewed source commits for Pasion JOSE, Palpo or Palpo Core.
- Expired, future-dated, duplicated or longer-than-30-day review records.
- Stale dispositions after a vulnerable dependency is fixed or removed.
- Malformed reports or a disposition that calls a vulnerable version resolved.

It does not use `cargo audit --ignore`. Existing unresolved findings and warnings
are printed on every run. The current expiration date is recorded in the [review policy](../security/dependency-policy.json) under `expires_on`. Updating
that date requires rechecking the call paths, affected operations, upstream fixes
and source revisions; it is not an automatic renewal.
Review dates explicitly use Asia/Shanghai, including on UTC GitHub runners.

On 2026-11-03, the password registration continuation fix moved the locked
Pasion revision from `881ae7a` to `7967064`. The Pasion JOSE and keystore trees
and the resolved dependency graph are unchanged; the only upstream source
changes are the registration handler and browser routing. The reviewed source
pin follows that revision. Findings, dispositions, and the original expiration
are unchanged.

The subsequent update to Pasion main `83e52e5` keeps the same JOSE and
keystore source trees. The Server lockfile updates `cron` to 0.17.0 and
already contains `hyper-util` 0.1.21. The reviewed source pin follows the new
revision without changing dispositions or the expiration.

The `Dependency risk policy` workflow runs on PRs, main pushes, weekly and manual
dispatch. Cargo Dependabot updates run weekly. Local offline reproduction may use
`--no-fetch` only after the advisory database has already been fetched.

On 2026-11-04, upstream main advanced to `37d6e30`. Pasion's JOSE,
keystore, registration handler and browser source trees remain identical to
`83e52e5`. The Server graph updates the process/Tokio OpenTelemetry
instrumentation to 0.3.0 and drops its unused OpenTelemetry 0.32 generation.
The reviewed source pin follows the new revision; existing risk dispositions
and their expiration remain unchanged.

On 2026-11-16, the repair review moved the Pasion source pin to
`716abc5e684be44e7b2883c38f328fdae500f769`. Its JOSE and keystore source trees
are identical to the prior `37d6e30` review. That graph still had two
vulnerability records and five informational warnings; legacy rand 0.7.3 has
left the graph and its stale disposition was removed. Fresh RustSec database
commit `02e2517f457a359fc6d3440ea4560c8ea188fee8` confirms the RSA patched range.
The review date and advisory fingerprints were updated explicitly; the
expiration remains **2026-11-29**. No vulnerable package was relabeled fixed.

On 2026-12-27, the dependency risk review was re-verified against `Cargo.lock`
and the pinned `palpo` (`18d8e9ed`) and `pasion-jose` (`932937cd`) sources. All
four reviewed unmaintained warnings (`pin-utils 0.1.1` wasm32-only via
`reqwest-retry`, `paste 1.0.15`, `chrono 0.4.45` transitive via
`cedar-policy-core` after the workspace Jiff migration, and `async-std 1.13.2`
optional via `lettre`) remain unchanged with zero vulnerability records. The
policy expiration was renewed to **2027-01-26**.
