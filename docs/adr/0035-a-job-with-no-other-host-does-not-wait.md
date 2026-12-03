# 0035 A job with no other host to run on does not wait

Status: Accepted
Date: 2026-12-02

## Context

ADR 0032 gave a Light job a fast lane and let it run on the local binary as
soon as its own light pool was full. A Heavy job kept the ADR 0008 rule:
poll for a slot for `queue_wait_secs`, then log one line and run locally.
ADR 0030 said the same for an input no host covers.

On a config with one `local = true` host and `fallback_local = true`, no other
machine can free a slot. The wait did cap concurrency there: when the holder
freed the slot in time, the waiting job took it and ran after the holder, so the
two were serialized. When it did not free in time, the fallback ran the job on
this machine anyway and the wait only added delay. That delay lands on
Jellyfin's critical path: it holds the request for the first HLS segment until
the job starts, and hls.js abandons a fragment after 20 s. The change trades
that cap for latency: the fallback now starts the job at once beside the holder.

Measured on the client (one local host, `concurrency` sized to 1) with
a SyncPlay group of two viewers:

- Each viewer opens its own Jellyfin session, so each one needs its own remux
  job. The second job waited 32 to 51 s (`elapsed_us` on its `started` event).
- Six jobs printed `no worker slot after 60s, running locally` and ran anyway.
- The browser reported `fragLoadTimeOut`, Jellyfin logged `A task was canceled`
  and killed ffmpeg (exit 137) ten times in seven minutes. Every retry started
  the same remux from zero, because the cancelled job deletes its segments.
- The transcode was never at fault: every attempt was `-codec:v:0 copy` and
  exited 0.

## Decision

`Scheduler::has_remote_candidate` answers whether a host that is not this
machine advertises every capability the job needs and declares a root for
every input. A live down verdict does not remove a host: it expires within
`down_ttl_secs` and the janitor retests the host meanwhile, so the wait is
what lets the job reach that worker. When no host qualifies and
`fallback_local` allows the fallback, the dispatch wait is zero. A forbidden
fallback keeps the wait even then: it is the queue for this machine's own
slot, and ADR 0019's refusal comes after it. Everything else is unchanged:
the slot is still taken when one is free, the local fallback still runs, and
the log line says which case applied:

```text
rrffmpeg: no other host can take this job, running locally
```

The configured `queue_wait_secs` is still honoured whenever a remote candidate
exists or the fallback is forbidden, and still names itself in
`no worker slot after 60s`.

## Consequences

- A single-host config with the fallback allowed starts its jobs at once. The
  cap no longer delays them, but it no longer serializes them either: before
  this change a job waited for the held slot, and if the holder freed it within
  `queue_wait_secs` the job took that slot and ran after it. Now the fallback
  runs at once beside the holder, even when its slot would have freed soon, so
  two heavy jobs on a cap-1 host can overlap where before they were serialized
  whenever the holder freed in time. An operator who wants the cap enforced
  sets `fallback_local = false`, the switch ADR 0019 added: the wait then stays
  as the queue for this machine's own slot, but a job that cannot start within
  it is refused, so a second viewer still fails after the full wait.
- A multi-host config keeps the wait only for a host that `has_remote_candidate`
  accepts: a machine that is not this one, advertises every capability the job
  needs and declares a read root for every input. A worker that lists `qsv`
  beside a job that needs `vaapi`, or a worker that mounts none of the input
  roots, does not qualify, so the wait is dropped and the local fallback
  overlaps the held slot exactly as on one host. When a candidate does exist,
  the wait still lets the job reach a better host instead of encoding on a
  client without a GPU, and still gives the janitor time to retest a host
  another process marked down, a live down verdict included.
- Waiting did cap concurrency on a single host: a job that got the freed slot
  ran after the holder, not beside it. Removing the wait removes that ceiling
  along with the delay. The local fallback takes no lease and does not count
  toward the heavy cap, so nothing bounds it: with the slot held, each arriving
  job starts one local ffmpeg beside the holder, including when the holder
  would have freed the slot inside the wait. A cap of 1 on one machine admits
  the holder plus every such job, N+1 processes, not two, and an operator
  sizing memory must not read two as a ceiling.
- `rrffmpeg-stats` is unaffected. The fallback path logs no `started` or
  `finished` event, before and after this change.

## Alternatives rejected

- Refuse the job when no slot is free. ADR 0006 already rejected it: Jellyfin
  handles a failed transcode worse than a slow success, and the fallback exists
  to keep playback alive.
- A per-kind cap, so a remux does not compete with an encode. The heavy pool is
  shared and the journal sizes it from the slowest realistic job (ADR 0033);
  a per-kind cap needs per-kind pools, which is a larger decision than this one.
- Classifying a copy-only remux as Light. A remux still reads the whole file
  and writes every segment, so it is not the cheap frame read ADR 0032 had in
  mind. Worth its own record if it comes back.
- A config key to choose between waiting and not waiting. The rule has one right
  answer per config shape, and `fallback_local` already expresses the intent.

## Measure

`a_single_local_host_does_not_wait`, `a_forbidden_fallback_keeps_the_wait`,
`a_remote_candidate_keeps_the_wait` and `a_down_verdict_keeps_the_wait` in
`tests/no_remote_candidate.rs` hold the slot with a real `flock` from another
process, or publish a live down verdict: the first returns in milliseconds
with `queue_wait_secs = 60`, the others still spend their 2 s and name them.
