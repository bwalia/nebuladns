# Runbook — DnsFailover

## Summary

`nebula-dns-failover` probes edge POP `/healthz` endpoints and rewrites **managed**
DNS records so a hostname fails over from primary (lon1) to secondary (lon2) when
the primary stays down, then fails back when healthy again.

DNS-only: clients discover the new IP after **TTL + recursive cache** expiry.
Expect RTO roughly `2–3 × TTL` (TTL 30s → ~60–90s under typical resolvers).

## Severity

Alerts (rules in `deploy/prometheus/nebuladns.rules.yml`, sections below):

| Alert | Severity |
|---|---|
| `NebulaDNSFailoverControllerDown` | `page` |
| `NebulaDNSFailoverApplyFailing` | `page` |
| `NebulaDNSFailoverBothPopsDown` | `page` |
| `NebulaDNSFailoverPopDown` | `ticket` |
| `NebulaDNSFailoverFlapping` | `ticket` |
| `NebulaDNSFailoverManualOverrideStale` | `ticket` |

## Impact

Hostname may keep pointing at a dead edge until TTL expires after a successful
failover apply. If both POPs are down the controller **fail-opens** (keeps
last-known-good DNS) and alerts — it never blanks the RRset.

## Architecture

Pick **one** provider. NebulaDNS and Cloudflare are alternatives, not stacked.

| Mode | Zone nameservers | Need NebulaDNS host? | Token |
|------|------------------|----------------------|-------|
| `provider.type = "nebuladns"` | e.g. `ns1.nebuladns.net` (+ `ns2…` for secondary) | **Yes** — NebulaDNS serves `:53` and the record API | `NEBULA_API_TOKEN` |
| `provider.type = "cloudflare"` | Cloudflare NS | **No** for failover writes | `CF_API_TOKEN` |

**Do not confuse:**

| Name | Layer |
|------|--------|
| `ns1` / `ns2.nebuladns.net` | Authoritative **DNS servers** for the zone (NebulaDNS primary / secondary). |
| `lon1` / `lon2` | Edge **traffic** POPs. Failover points application A records at these IPs. |

`nebula-dns-failover` always needs a **control host**. That is separate from hosting NebulaDNS (only required in NebulaDNS mode).

Full diagrams: [`crates/nebula-dns-failover/README.md`](../../crates/nebula-dns-failover/README.md#system-architecture).

## Where to run

Run on a **control host that is not the POP under test** (or accept SPOF if the
controller shares fate with secondary). Do not rely solely on in-POP probes.

## Config & secrets

| Secret / path | Purpose |
|---------------|---------|
| `/etc/nebuladns/dns-failover.toml` | Hostnames, POPs, provider, hysteresis |
| `NEBULA_API_TOKEN` | Bearer for NebulaDNS `PUT /api/v1/zones/.../records` (fail-closed) |
| `CF_API_TOKEN` | Cloudflare Zone → DNS → Edit (only if `provider.type = "cloudflare"`) |
| `FAILOVER_API_TOKEN` | Bearer for `POST /v1/hostnames/...` break-glass and `POST /v1/agent/mode/...` |
| `ANTHROPIC_API_KEY` | Claude API key for the `[agent]` reviewer (or `ANTHROPIC_AUTH_TOKEN`). Env only; a key in the TOML is rejected. Without one the agent stays off |
| `FAILOVER_AGENT_MODE` | Optional `off` / `shadow` / `act` override for `[agent] mode` |

A hostname should be managed by **either** static multi-A provisioning **or** this
controller, not both. Cloudflare writes carry comment marker
`nebula-dns-failover | hostname=… | policy=… | v=1`. Unmarked records are never
deleted. NebulaDNS ownership is config membership of the FQDN.

## Dashboards / signals

- `NebulaDNS Overview` → **Failover controller** row: serving state, POP health, state
  changes, DNS apply results, transition history.
- `GET http://127.0.0.1:9119/v1/status`
- `GET http://127.0.0.1:9119/metrics`

| Metric | Meaning / alert on |
|---|---|
| `nebula_dns_failover_pop_up{pop}` | POP health after hysteresis. Alert: `== 0` for 2m |
| `nebula_dns_failover_state{hostname}` | 1 primary · 2 secondary · 3 active-active · 4 both down · 5/6 manual. Alert: `!= 1` for 10m (stuck failed over or a forgotten override) |
| `nebula_dns_failover_serving_target{hostname,target}` | 1 for the record value now live (`CNAME:lon2.pop0.uk.` or comma-joined IPs) |
| `nebula_dns_failover_probe_success{pop,url}` | Last result of each health URL |
| `nebula_dns_failover_consecutive_failures{pop}` | Failed rounds in a row; the POP flips at `consecutive_fail` |
| `nebula_dns_failover_probes_total{pop,result}` | Probe rounds (ok/fail) before hysteresis — flapping shows here first |
| `nebula_dns_failover_serve_check_success{pop,url}` | The real hostname fetched **at that POP's IP**. Alert on the standby: `== 0` for 15m means a failover would serve errors |
| `nebula_dns_failover_serve_check_status_code{pop,url}` | Its HTTP status; 0 = TLS/transport error or timeout (expired cert on the standby shows as 0) |
| `nebula_dns_failover_dns_apply_total{hostname,result}` | noop / planned / applied / error. Alert: rate of `error` > 0 for 5m |
| `nebula_dns_failover_transitions_total{hostname,from,to,reason}` | Serving-state changes |
| `nebula_dns_failover_last_reconcile_unixtime` | Last pass with no apply error (noop counts). **Liveness**: alert when `time() - x > 120` |
| `nebula_dns_failover_last_success_unixtime` | Last write that *changed* a record. Old in steady state by design; do not alert on it |
| `nebula_dns_failover_build_info{version}` | Running build |

### Serve checks

`health_urls` say whether a POP is up; they don't say whether it can serve a
given site. Add `serve_checks` to a POP to fetch real hostnames at that POP's IP
(DNS pinned, real SNI and Host, redirects not followed, 2xx/3xx pass):

```toml
[pops.lon2]
public_ipv4 = "85.190.106.189"
health_urls = ["https://lon2.pop0.uk/healthz"]
serve_checks = ["https://test.failover.nebuladns.net/pop.json", "https://workstation.co.uk/"]
```

They run alongside the health probes on every tick and never change POP health
or the deterministic plan. They feed the `serve_check_*` metrics and are the main
evidence the AI reviewer (below) uses. Keep the list to a handful of
representative hosts per POP: each one is a request to the edge every `interval`.

## AI reviewer (`[agent]`)

Design and limits: [ADR 0003](../decisions/0003-failover-ai-agent.md). Short version:
the deterministic policy still decides. When a round needs judgement, one Claude
call reviews it, deterministic guardrails filter the answer, and only in `act`
mode does an accepted answer change what DNS is written, for a bounded time.

The agent is triggered by:

| Trigger | When |
|---|---|
| `failover` / `failback` / `target_change` | The plan differs from the record that is written |
| `both_down` | Fail-open: no POP is up |
| `serving_pop_degraded` | A serve check on the serving POP failed `serve_check_trigger_rounds` in a row |
| `flapping` | A POP flipped up/down `flap_flips` times in its last 30 rounds |

An unchanged situation is re-reviewed at most every `reevaluate_after`.

It can answer `proceed` (the default), `hold` (keep the current record up to
`max_hold`; once per `hold_cooldown`), `failover` / `failback` (pin a POP for
`directive_ttl`, renewable), or `escalate` (no change; pages a human).

| Mode | Effect |
|---|---|
| `off` | Not called. Controller behaves exactly as before |
| `shadow` (start here) | Decides and records. DNS is never changed. Compare `agent_agreement_total` and the rationales with what happened |
| `act` | Accepted decisions become directives. Each round waits at most `timeout` for the call |

What the guardrails enforce (rejections: `agent_guardrail_rejections_total{rule}`):

- Never move traffic to a POP that is not up (`target_not_up`) or whose serve checks are failing (`target_serve_failing`).
- A failover or failback the plan does not want needs evidence: the POP being left has failed a serve check `serve_check_trigger_rounds` rounds in a row, or a POP is flapping (`no_evidence`).
- Keeping traffic on a down POP (a hold) is allowed only if the destination is failing serve checks (`hold_on_down_target_without_evidence`).
- Holds are clamped to `max_hold`, once per hostname per `hold_cooldown` (`hold_cooldown`).
- Nothing but `proceed` / `escalate` while both POPs are down (`both_down_fail_open`).
- `min_confidence` (`low_confidence`), `max_actions_per_hour` (`action_rate_limit`) and `max_calls_per_hour` (skip reason `call_budget`).
- Manual overrides win: hostnames with an override are never reviewed, and an override drops any directive.
- Pins are revoked as soon as their POP goes down (`directive_events_total{reason="revoked_target_down"}`).
- Any LLM failure (timeout, HTTP error, refusal, truncated or invalid JSON) moves to the next backend of the chain. If none answers, the deterministic plan stands. Failing backends are circuit-broken (see below).

Inspect and control it:

```bash
curl -s http://127.0.0.1:9119/v1/agent/status | jq            # mode, budgets, directives, backends[] breakers
curl -s 'http://127.0.0.1:9119/v1/agent/decisions?limit=5' | jq  # steps, tokens, rationale, verdicts
# Kill switch: drop authority now (drops every directive; cannot go above the configured mode)
curl -s -XPOST -H "Authorization: Bearer $FAILOVER_API_TOKEN" http://127.0.0.1:9119/v1/agent/mode/shadow
```

Every invocation is written to the audit log as an `agent_decision` line. That line holds
the whole record: the trigger, the four steps with their durations (`snapshot`,
`llm`, `guardrails`, `execute`), token usage, the model that served the call, and,
per hostname, the plan, what was requested, the confidence, rationale, risks,
verdict and outcome. Directive changes are `agent_directive` lines
(installed / renewed / expired / satisfied / revoked_target_down / cleared_*).
The nebula-mcp tools `failover_agent_status` and `failover_agent_decisions`
read the same endpoints.

| Metric (`nebula_dns_failover_agent_` prefix) | Meaning / alert on |
|---|---|
| `mode{mode}` | 1 on the active mode |
| `invocations_total{trigger,result}` | Reviews by most severe trigger; result `ok`, `timeout`, `refusal`, `invalid`, `truncated`, `api_error`, `rate_limited`, ... Alert: nothing `ok` for 30m |
| `skipped_total{reason}` | `cooldown`, `call_budget`, `busy`, `all_backends_open`, `ha_passive`, `no_credentials` |
| `triggers_total{hostname,trigger}` | Hostnames sent for review |
| `decisions_total{hostname,action,outcome}` | outcome `executed` / `shadow` / `rejected` / `fallback`. Alert: any `escalate` |
| `guardrail_rejections_total{rule}` | Blocked decisions. Alert: > 3/h for a rule |
| `agreement_total{agreed}` | Agreement with the deterministic plan: the shadow-mode scorecard |
| `step_duration_seconds{step}` | Histogram per step; `llm` is the one that matters |
| `tokens_total{kind}` | input / output / cache_read / cache_write |
| `responses_total{model}` | Served-by model (a refusal fallback shows a different model) |
| `confidence{hostname}` | Latest decision confidence |
| `directives_active{kind}` | Active `hold` / `pin`. Alert: any hold (page), a pin for 30m (ticket) |
| `directive_events_total{reason}` | Directive lifecycle |
| `calls_remaining`, `actions_remaining` | Rolling-hour budgets |
| `last_decision_unixtime` | Last completed review |

### Fallback chain of Claude backends (`[[agent.backends]]`)

One review walks an ordered chain of backends inside a single deadline
(`agent.timeout`, default 25s). The first backend that answers wins. A
failed backend hands over to the next one at once. When every backend fails,
the deterministic plan is written exactly as it would be without an agent,
so the agent can delay a failover by at most `agent.timeout` and can never
block one.

```toml
[agent]
mode = "act"
timeout = "25s"            # whole-chain deadline per review
breaker_failures = 2       # consecutive failures that open a backend's breaker
breaker_cooldown = "1m"    # first open period; doubles per failed trial, capped
breaker_max_cooldown = "10m"

[[agent.backends]]
name = "opus"
model = "claude-opus-5-5"
timeout = "12s"            # per attempt, capped by what is left of agent.timeout

[[agent.backends]]
name = "sonnet"
model = "claude-sonnet-5-5"
timeout = "8s"

[[agent.backends]]
name = "haiku"
model = "claude-haiku-5-5"
effort = "low"
timeout = "5s"             # refusal_fallback is forced off: Haiku has none

# Optional: a second account or gateway, so one key or org outage is survivable.
# [[agent.backends]]
# name = "gateway"
# api_base = "https://llm-gateway.internal"
# api_key_env = "FAILOVER_GATEWAY_API_KEY"
```

Every backend has its own circuit breaker. In `closed` it sends requests.
After `breaker_failures` consecutive availability failures (timeout,
transport, 429, 5xx/529, invalid or truncated output) it goes to `open` and
is skipped without a request. When the cooldown ends it goes to `half_open`
and sends one trial: success closes the breaker, failure reopens it for twice
as long. A refusal moves to the next backend but does not trip the breaker,
because refusals are about content, not availability. When every breaker is
open, reviews are skipped (`skipped_total{reason="all_backends_open"}`) and
the deterministic plan stands. Without `[[agent.backends]]`, one backend
called `primary` is built from `model` / `api_base` / `effort`.

Every decision record lists `attempts` (backend, model, result, duration) and
`backend` (which one answered). The `llm` step detail shows the path, e.g.
`opus=api_error -> sonnet=ok`.

| Metric (`nebula_dns_failover_agent_` prefix) | Meaning |
|---|---|
| `backend_requests_total{backend,result}` | Attempts per backend: `ok`, `timeout`, `api_error`, `rate_limited`, `breaker_open`, `no_budget`, `no_credentials`, ... |
| `backend_latency_seconds{backend}` | Attempt latency |
| `backend_breaker_state{backend}` | 0 closed, 1 half-open, 2 open. Alert: open for 10m |
| `chain_failovers_total{from,to}` | Reviews that moved down the chain |
| `chain_exhausted_total` | No backend answered. Alert: any in 15m |

## Controller fallback chain (`[ha]`)

Without `[ha]`, one controller is a single point of failure: if ns1 is down,
nothing moves `edge.pop0.uk`. With `[ha]`, several controllers run the same
config, and only the most preferred healthy one writes DNS.

```toml
# ns1 (cloud001)                      # ns2 (vps002): same file, except
[ha]                                  # [ha]
cluster = "pop0-uk"                   # cluster = "pop0-uk"
node = "ns1"                          # node = "ns2"
priority = 0                          # priority = 1
takeover_after = 3                    # [[ha.peers]]
yield_after = 3                       # name = "ns1"
peer_timeout = "3s"                   # url = "http://72.62.211.28:9126"
stale_after = "2m"                    # priority = 0

[[ha.peers]]
name = "ns2"
url = "http://85.190.106.88:9126"
priority = 1
```

- Every node probes and plans every round. Passive nodes plan read-only (as in
  `dry_run`), so they take over with a warm view. Their applies count as
  `dns_apply_total{result="standby"}`, and they do not count transitions or
  call the agent.
- Each round, every node polls its peers' `GET /v1/ha/heartbeat`, opening a
  fresh connection each time. A node is unhealthy when its provider calls fail
  or its last good reconcile is older than `stale_after`. So a primary with a
  broken Cloudflare token, or a wedged loop, is replaced just like a dead one.
- A standby takes over after the more preferred peer has failed
  `takeover_after` polls in a row (≈ `takeover_after × interval`, 30s at the
  defaults). It yields once that peer has been healthy for `yield_after`
  polls. A returning primary waits until the active standby has yielded (it
  does not write alongside it), so the hand-back has no overlap.
- Chains longer than two work too (ns1 → ns2 → ns3): each node defers to every
  more preferred peer that is up.
- Split brain needs a partition between controllers while both still reach
  Cloudflare. Both then write from their own probes, which agree unless the
  partition also splits their view of the POPs. Alerts:
  `NebulaDNSFailoverSplitBrain` and `NebulaDNSFailoverNoActiveWriter`.

```bash
curl -s http://127.0.0.1:9126/v1/ha/status | jq      # role, reason, peers + streaks
curl -s http://127.0.0.1:9126/v1/ha/heartbeat | jq   # what peers see
```

| Metric (`nebula_dns_failover_ha_` prefix) | Meaning |
|---|---|
| `active{cluster,node}` | 1 on the DNS writer. `sum by (cluster)` must be 1 |
| `healthy{cluster,node}` | What this node reports to its peers |
| `priority{cluster,node}` | Place in the chain |
| `peer_up{cluster,peer}` | Peer considered up (after hysteresis) |
| `peer_polls_total{peer,result}` | `ok`, `unhealthy`, `unreachable`, `bad_response`, `wrong_cluster` |
| `role_changes_total{to}` | Takeovers (`active`) and yields (`passive`) |

The heartbeat port must be reachable between controllers (firewall ns1 ↔ ns2
on the status port). The heartbeat is read-only and carries no secrets.

Interactive walkthrough of every scenario for `www.workstation.co.uk`:
[`docs/failover/workstation-failover.html`](../failover/workstation-failover.html).

Rollout: enable `shadow` on one controller, then read a week of
`/v1/agent/decisions` and `agreement_total`. Move to `act` only after a real or
drilled outage where the shadow decisions were right. Leave `max_actions_per_hour`
low.

## Diagnosis

```bash
curl -s localhost:9119/v1/status | jq .
curl -s localhost:9119/metrics | grep nebula_dns_failover
# dry-run once against live health endpoints
nebula-dns-failover --config /etc/nebuladns/dns-failover.toml --once --dry-run
echo $?   # 0 ok, 2 config/auth, 3 apply failed, 4 both down (fail-open)
```

## Manual failover / failback

```bash
export TOK=…   # FAILOVER_API_TOKEN
# Force secondary
curl -s -X POST -H "Authorization: Bearer $TOK" \
  localhost:9119/v1/hostnames/abtesting.fictionally.org/failover
# Force primary
curl -s -X POST -H "Authorization: Bearer $TOK" \
  localhost:9119/v1/hostnames/abtesting.fictionally.org/failback
# Return to automatic (health-driven) — overrides are sticky until cleared
curl -s -X POST -H "Authorization: Bearer $TOK" \
  localhost:9119/v1/hostnames/abtesting.fictionally.org/auto
# Reconcile now
curl -s -X POST -H "Authorization: Bearer $TOK" \
  localhost:9119/v1/hostnames/abtesting.fictionally.org/reconcile
```

## Pilot cutover — `abtesting.fictionally.org`

1. Inventory current record (historically CNAME → `lon2.pop0.uk` on Cloudflare).
2. Prefer a test name first: `abtesting-failover-test.fictionally.org`.
3. Enable controller with `dry_run = true`; confirm `/v1/status` POP health.
4. Apply once (`dry_run = false`); replace CNAME with managed A(s) to POP `public_ipv4`.
5. Verify HTTPS still works; dig `@1.1.1.1` / `@8.8.8.8` after TTL.
6. Enable systemd unit; document break-glass endpoints above.
7. Optional chaos: controlled lon1 drain during a maintenance window.

## Remediation

- Flapping: raise `consecutive_fail` / `consecutive_ok` or set `failback_delay`.
- Wrong target: check `dry_run`, provider auth, and that unmarked CF records were not
  expected to move.
- Both down: restore at least one POP `/healthz`; DNS stays on last good until then.

## Alert: NebulaDNSFailoverControllerDown

Prometheus can't scrape the controller for 2 minutes. **Nothing is watching POP health**, so
a POP outage now will not move DNS. Records stay where they are, which is fine until a POP
fails.

```bash
systemctl status nebula-dns-failover
journalctl -u nebula-dns-failover -n 200 --no-pager
curl -s localhost:9119/v1/status | jq .
```
Exit codes in the logs: `2` config/auth, `3` apply failed, `4` both down. Fix and restart.
If it won't start and a POP is down right now, fail over by hand at the provider.

## Alert: NebulaDNSFailoverApplyFailing

The controller has decided on a target but **every DNS write fails** (5+ minutes), so the
record may still point at a dead POP. The serving-state panel shows the *decision*, not
what DNS serves; check the record itself:
```bash
dig @<authoritative-ns> <hostname> A +short
journalctl -u nebula-dns-failover -n 50 --no-pager | grep -i 'apply failed'
```
- `401` / `403`: token wrong or rotated (`NEBULA_API_TOKEN` / `CF_API_TOKEN`).
- `404`: wrong `zone_name`, or `api_base` points at the wrong process or port.
- `409 Idempotency-Key reused`: the pre-#97 controller bug. Upgrade the controller.
- Connection refused: the NebulaDNS admin API is down. See `NebulaDNSDown`.

If it can't be fixed quickly, set the record by hand at the provider, then put a manual
override on the hostname so the controller doesn't fight you.

## Alert: NebulaDNSFailoverBothPopsDown

Serving state `degraded` (4): neither POP passes health checks. The controller
**fail-opens**: DNS stays on the last good target and is never blanked.
1. Is it really both POPs, or the controller's network? Probe the health URLs from another
   host.
2. If only the controller's view is broken, fix its network. DNS is untouched meanwhile.
3. Otherwise restore at least one POP; the controller fails over or back on its own.

## Alert: NebulaDNSFailoverPopDown

One POP has failed health checks for 5 minutes (`ticket`). Hostnames with it as primary
should already be on the secondary: confirm on the serving-state panel and with `dig`.
Fix the POP; failback is automatic after `consecutive_ok` good probes (plus
`failback_delay`, if set).

## Alert: NebulaDNSFailoverFlapping

More than 4 serving-state changes in 30 minutes. Every flip waits out resolver caches
(about 2–3 × TTL), so flapping is worse than staying put. Raise `consecutive_fail` /
`consecutive_ok`, add `failback_delay`, or pin the hostname with a manual override while
the POP's health is investigated.

## Alert: NebulaDNSFailoverManualOverrideStale

A hostname has been in `manual_primary` / `manual_secondary` for over 4 hours. Overrides
are sticky, so health-driven failover is **off** for it. If the reason is gone, return it to
automatic:
```bash
curl -s -X POST -H "Authorization: Bearer $TOK" localhost:9119/v1/hostnames/<hostname>/auto
```

## Alert: NebulaDNSFailoverAgentHolding

The agent is delaying a failover or failback that the deterministic policy wants,
because it judged the destination worse (usually: serve checks failing there).
The hold ends by itself within `max_hold`.

1. `GET /v1/agent/decisions?limit=1`: read the rationale and the serve-check evidence.
2. Check the destination yourself (`curl --resolve host:443:<pop ip> https://host/`).
3. If the agent is wrong, `POST /v1/agent/mode/shadow` releases the hold on the next round.

## Alert: NebulaDNSFailoverAgentEscalated

The agent found no DNS move that helps: for example both POPs fail customer serve
checks, or the signals contradict each other. DNS is unchanged. Treat it like
NebulaDNSFailoverBothPopsDown: check certificates and upstreams on both edges.

## Alert: NebulaDNSFailoverAgentPinned

Traffic has been pinned to a POP by the agent for 30 minutes, renewed against the
deterministic plan. Find the serve check it cites, fix the POP being avoided, or
set an explicit manual override so the state is deliberate rather than renewed by a model.

## Alert: NebulaDNSFailoverAgentFailing

Every review in 30 minutes failed. Failover still works deterministically.
`GET /v1/agent/status` → `last_error`. Typical causes: 401 (key rotated or
missing), 429 (rate limit), timeouts (raise `agent.timeout` or lower `effort`),
`refusal`, or `invalid` (unexpected output).

## Alert: NebulaDNSFailoverAgentGuardrailRejections

The model keeps proposing actions the guardrails block. One rule firing often
means the prompt, a threshold (`min_confidence`, `max_hold`) or a signal
(serve checks pointing at the wrong host) needs attention. Read the rejected
rationales in `/v1/agent/decisions`.

## Alert: NebulaDNSFailoverAgentBudgetExhausted

`max_calls_per_hour` is used up, so reviews are skipped. Something keeps changing
the fingerprint (a flapping POP, a noisy serve check). Fix the noise before
raising the budget.

## Alert: NebulaDNSFailoverAgentBackendOpen

One backend of the Claude chain has been circuit-broken for 10 minutes. Reviews
still run on the next backend. Read `GET /v1/agent/status` `backends[].last_error`:
`401`/`403` means a bad key (check the backend's `api_key_env`), `429` means quota,
`529`/`5xx` means provider overload or an outage. The breaker retries by itself
(one half-open trial per cooldown).

## Alert: NebulaDNSFailoverAgentChainExhausted

No backend answered a review, so the deterministic plan was written unreviewed.
Failover was not blocked; it was delayed by at most `agent.timeout`. If this
repeats, check egress from the controller to the API hosts, and whether every
backend shares one key or org (give the last link its own `api_key_env`).

## Alert: NebulaDNSFailoverNoActiveWriter

Every controller in the cluster is passive, so a POP failure would not move
traffic. On each node, `GET /v1/ha/status`: `reason` says what each one waits
for. Usually one node reports `unhealthy` (provider auth, stale reconcile) while
another still counts it as up. Fix the unhealthy node, or stop it so the next one
takes over after `takeover_after` rounds. Break-glass: the manual
`/v1/hostnames/:name/failover` on any node with a working provider token.

## Alert: NebulaDNSFailoverSplitBrain

More than one controller is writing. They cannot reach each other's heartbeat
(firewall, routing, a node's listener down) but both reach Cloudflare. If
`serving_target` agrees on both, the impact is nil. If they disagree, the
record flaps. Restore ns1 ↔ ns2 reachability on the status port, or stop the
less preferred writer.

## Alert: NebulaDNSFailoverStandbyWriting

A standby has been the writer for 10 minutes: the preferred controller is
down or unhealthy. Failover still works, but one more controller loss
leaves the cluster without a writer. Bring the primary back. It waits for
the standby to hand back, so there is no overlap.

## Alert: NebulaDNSFailoverPeerDown

A peer's heartbeat has failed past `takeover_after`. Check the peer's service,
its status port, and the firewall between controllers.

## Related

- [ADR 0003 — AI reviewer for DNS failover](../decisions/0003-failover-ai-agent.md)
- Crate README + flow diagrams: [`crates/nebula-dns-failover/README.md`](../../crates/nebula-dns-failover/README.md)
- ADR [`0002-fast-record-api.md`](../decisions/0002-fast-record-api.md)
- Binary: `crates/nebula-dns-failover`
- Deploy: `deploy/dns-failover/`
