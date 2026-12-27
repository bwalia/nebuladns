# ADR 0003 — AI reviewer for DNS failover

- **Status**: Proposed
- **Date**: 2026-12-19
- **Deciders**: @bwalia

## Context

`nebula-dns-failover` decides from `/healthz` with hysteresis. The deterministic
rules are fast and predictable, but they can't weigh evidence that doesn't fit a
threshold:

- A standby can be "up" and still unable to serve customer sites. On the live
  edges lon2 passes `/healthz` but returns 502 for `test.failover.nebuladns.net`,
  and lon2's certificate for `workstation.co.uk` expired. A failover to lon2 would have
  swapped one outage for another. The serve checks (PR #117) measure this, but
  by design nothing acts on them.
- A POP that is up but failing customer traffic never triggers a failover.
- Flapping, both-down and "what is actually wrong" calls need a human to read
  several signals together.

We want a reviewer that reads all of the signals at decision time. It must make
failover no less safe, and every step it takes must be observable.

## Decision

Add an optional `[agent]` to the controller that calls Claude (Messages API,
`claude-opus-5-5`, structured JSON output, explicit `effort`, server-side
refusal fallback) **only when a round needs judgement**: a proposed transition,
both POPs down, a serving POP failing serve checks, or a flapping POP.

- **The deterministic policy still runs first.** The agent reviews its plan; it
  never replaces the controller. With the agent off, or on any LLM failure, the
  behaviour is unchanged.
- **Five actions:** `proceed`, `hold` (delay a transition), `failover` /
  `failback` (pin a POP), `escalate` (change nothing, page a human).
- **Deterministic guardrails** in code filter every answer: never move to a POP that is
  down or failing serve checks; agent-initiated moves need observed evidence
  (a serve-check failure streak, or flapping); holds are bounded (`max_hold`, one per
  `hold_cooldown`) and may keep traffic on a down POP only when the destination
  is failing too; nothing but proceed/escalate while both POPs are down;
  confidence threshold; hourly budgets for both LLM calls and actions;
  manual overrides always win; pins are revoked once their POP goes down.
- **Modes:** `off` (default), `shadow` (decide and record, never touch DNS),
  `act`. The runtime kill switch `POST /v1/agent/mode/{mode}` can only lower
  authority below the configured mode; leaving `act` drops all directives.
- **Directives, not overrides.** Accepted actions become time-limited
  directives inside the agent (hold ≤ `max_hold`, pin ≤ `directive_ttl`). They
  never touch the sticky manual overrides operators use.
- **Observable per step.** Each invocation records `snapshot → llm → guardrails →
  execute` with durations, tokens, served-by model, and per-hostname plan /
  request / confidence / rationale / verdict / outcome. These go to metrics
  (`nebula_dns_failover_agent_*`), the NDJSON audit log (`agent_decision`,
  `agent_directive`), `GET /v1/agent/{status,decisions}`, and the nebula-mcp tools.

- **Two fallback chains, so that neither the agent nor the controller is a
  single point of failure.**
  - *Agent backends* (`[[agent.backends]]`): an ordered chain, e.g. Opus 5.5 →
    Sonnet 5.5 → Haiku 5.5, optionally ending on a separate key or gateway. All
    attempts share one deadline (`agent.timeout`). Each backend has a circuit
    breaker (closed → open after `breaker_failures` → one half-open trial per
    cooldown, doubling up to `breaker_max_cooldown`). When the whole chain
    fails, the deterministic plan stands.
  - *Controllers* (`[ha]`): ns1 → ns2 (→ more) run the same config. Only the
    most preferred healthy node writes. The others plan read-only and take
    over after `takeover_after` missed or unhealthy heartbeats. A returning
    primary waits for the standby to hand back, so a planned recovery has no
    dual-writer window.

## Rationale

- Reviewing the plan rather than generating one keeps the proven path in charge.
  The agent can only add bounded delay or bounded redirection, and only with evidence
  the controller can check itself.
- Calling only on triggers, with a fingerprint cooldown, keeps cost and latency
  small: a steady state makes zero calls, and an incident makes a handful.
- Structured output plus strict parsing (an unknown action is invalid) means no
  free-text answer can reach DNS.
- Shadow mode gives a measurable trial (`agreement_total`, rationales next to
  what really happened) before any authority is granted.
- The snapshot contains only controller-derived data (health, statuses,
  latencies, config). Response bodies from the edges are never included, so the
  prompt-injection surface is limited to URLs from our own config. The system
  prompt also states that snapshot text is data.

## Consequences

- New dependency at decision time on api.anthropic.com in `act` mode. It is bounded
  by `timeout` (default 25s, on top of `consecutive_fail × interval`) across the
  whole backend chain. Open circuit breakers skip dead backends without a
  request, so an API outage cannot slow every round.
- A new secret, `ANTHROPIC_API_KEY`, read from the environment only. The TOML
  rejects key fields.
- Holds deliberately delay a failover by up to `max_hold`. That alerts as a page
  (`NebulaDNSFailoverAgentHolding`) so a human always sees it.
- The per-step metrics, alerts and audit events are new operational surface;
  they are documented in `docs/runbooks/DnsFailover.md`.
- Single-flight: at most one review is in flight per controller. With `[ha]`,
  only the active controller calls the agent (passive nodes record
  `skipped_total{reason="ha_passive"}`). Without `[ha]`, ns1 and ns2 each run
  their own controller and agent, and both may call.
- With `[ha]`, the controllers' status port must be reachable from each other.
  A partition between them while both still reach the provider gives two
  writers (alerted as `NebulaDNSFailoverSplitBrain`). They write from their own
  probes, so the record only flaps if the partition also splits their view of
  the POPs.

## Alternatives considered

- **Let the LLM write DNS directly / tool use against the provider.** Rejected:
  no bounded blast radius, hard to audit, and an API outage would become a DNS outage.
- **Make serve checks a deterministic failover input.** Partly useful, but a
  threshold can't tell "one vhost on the standby is broken" from "the standby
  can't serve", and it needs per-host mapping between managed records and
  customer sites. It may still be worth adding alongside the agent.
- **Managed Agents / long-running agent loop.** Rejected for this path: the
  decision is a single bounded classification over a snapshot, and it must stay
  on the controller's own timeout and failure semantics. A single Messages API
  call is the simplest tier that fits.
- **Smaller/cheaper model by default.** Left to operators (`agent.model`); calls
  are rare, so the default favours decision quality.
