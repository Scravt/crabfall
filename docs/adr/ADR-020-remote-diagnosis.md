# ADR-020 — Diagnosis at a distance

Status: **accepted** · 13 Dec 2026 · extends [ADR-005](ADR-005-diagnosis.md) and [ADR-018](ADR-018-diagnosis-v03.md)

## Context

Until December every run was on loopback or inside WSL. Then `market-api` went up on a free Oracle Cloud machine (1 ARM OCPU, 6 GB, Caddy with TLS through `sslip.io`), about 42 ms away from the generator. The first runs against it passed every check, but three findings were wrong:

1. **`time_split` blamed the handler for the distance.** `search` at p50 62 ms: "97% waiting for the server's first byte: the time is in the handler". 42 of those ms are the round trip; the server answers in ~18 ms. On loopback the round trip is ~0.1 ms, so the rule never had to tell them apart.
2. **The same with an upload.** `upload_file` (1 MB per request): "100% waiting for the first byte… the time is in the handler". The TTFB clock runs while the body leaves through the generator's upstream link.
3. **A breaking point that wasn't one.** `upload` with a rate ramp to 8 it/s and `max_vus: 50`: "Breaking point at ~6 it/s: p95 goes from 352 ms to 223 ms and 19 iterations are dropped". Latency went *down*. The drops came from the generator: with 1–2 s of `think` after each of three steps, an iteration holds its VU ~5–8 s, so 8 it/s need ~50–65 VUs (Little's law). On top of that, 20 of the 50 VUs never loaded: the login is rate limited at 30 per minute per IP, and every VU comes from the same IP.

## Decision

### 1. The round trip is its own part in `time_split`

- **Measure:** the round trip is the fastest TCP `connect` p50 of the run. TCP's handshake is one round trip, and it's already measured per new connection. When the load reuses the connections opened by `vu_setup` (the login), the steps never connect; for that, `vu_setup` and `vu_refresh` now record `connect_ms` per step too.
- **Split:** the TTFB becomes `network` (the round trip, at most the TTFB) plus `server` (the rest). `network` is a fourth part next to `server`, `download` and `before_sending`, with the same 60% threshold.
- **`network` dominant** (`info`): "the distance, not the server, which answers in ~18 ms". The causes say how to measure the server (generate from the same region) and that the code can't lower it (a closer region or a CDN can).
- **`server` dominant** subtracts the round trip and says so ("without the ~42 ms round trip").
- **With an upload** (≥ 64 KB sent per request), a dominant `server` no longer says "the handler": the time is between sending the body and the first byte, and the first cause is the generator's upstream link, then what the handler does with the body. The TTFB clock can't separate them.
- Evidence: `network_p50_ms`; `server_p50_ms` no longer includes the round trip.
- No round trip measured (old runs, every connection opened before the first sample): nothing is subtracted, as before.

### 2. `vus_exhausted`: dropped iterations that aren't the server

When iterations are dropped (more than 1%, as `capacity_exceeded`), the question is what the VUs were doing. If the server is the limit, the VUs spend almost all their time waiting for it. If the pauses are, they spend it sleeping.

- **Iteration time:** with every VU busy, the run sustains `VUs ÷ iteration time` (Little's law), so iteration time ≈ `VUs ÷ sustained rate` in the windows with drops.
- **Waiting time per iteration:** the sum over steps of `mean latency × requests`, divided by the iterations started.
- **Busy share** = waiting ÷ iteration time. Under 50%, the finding is `vus_exhausted` (`medium`) and `breaking_point` and `capacity_exceeded` are not evaluated: they'd describe the server, and the server wasn't the limit.
- **VUs that never loaded:** the VUs that failed `vu_setup` don't count. With losses, the first cause says that more `max_vus` won't help until they can log in.
- **Advice:** `--max-vus` for the peak rate × iteration time × 1.2, or shorter `think`.

On the run above: 30 VUs, ~6 it/s sustained, 5.0 s per iteration and 0.36 s of it waiting for the server (7%): "the limit is `max_vus`, not the server".

### What stays

- The thresholds (50 ms floor, 60% share, 64 KB upload) don't change.
- On loopback nothing changes: the round trip is ~0.1 ms, and the earlier labs give the same findings.
- `bandwidth_limit` was right on the real link: the traffic grew to ~15 MB/s (both directions) following the load, without leveling off, so it said nothing. Seeing it fire on a real link needs a link that fills; the lab still covers that.
- A finding is stored in the language of the process that ran the load (the `--ask` window): `crabfall findings` doesn't translate it afterwards.

## Consequences

- A run against a far server now says where the time is: distance, upload, handler or the generator's VUs. Before, the agent would go optimize the handler for 42 ms of fiber.
- `vus_exhausted` uses means, not percentiles, for the waiting time; it's a ratio far from the 50% line in both directions (7% here; ~100% with a saturated pool), so precision doesn't matter.
- The round trip is a lower bound for the network part: a slow network can add queueing beyond one round trip, which still counts as server. Being conservative keeps the blame on the server only when the evidence says so.
