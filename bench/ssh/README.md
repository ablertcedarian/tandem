# bench/ssh

SSH transport benchmark (SPEC §13). The code is `crates/tandem-client/benches/ssh.rs`; it reuses
the e2e tests' loopback harness (`crates/tandem-client/tests/support`): a user-level `sshd` on a
free 127.0.0.1 port with a temp host key, `authorized_keys` and a passphrase-protected client
key, driven through the real `SshEnvironment` (system `ssh`, ControlMaster, askpass socket,
bootstrap probe, signed upload, `tandemd attach --stdio`).

```sh
sh apps/desktop/scripts/build-tandemd-musl.sh     # static, signed daemon (dev key)
TANDEM_TEST_TANDEMD=target/dist/tandemd-x86_64-unknown-linux-musl \
  cargo bench -p tandem-client --bench ssh
```

Without `TANDEM_TEST_TANDEMD` it signs and uploads the workspace's own `tandemd`. It skips
(prints `SKIP`) when no `sshd` binary exists.

## Run 2026-12-03 (devbox, 16 vCPU, OpenSSH 9.6p1, loopback, 9.2 MB musl tandemd)

First attach on a fresh host (host-key dialog and passphrase answered by the test's askpass
responder): **912 ms** = master 397 ms, probe 112 ms, upload 312 ms, attach 836 ms total.

| scenario | n | p50 ms | p95 ms | max ms |
|---|---|---|---|---|
| cold attach, live ControlMaster (to Welcome) | 20 | 221.0 | 284.9 | 292.0 |
| reattach, same environment (to Welcome) | 20 | 43.7 | 51.6 | 53.3 |
| cold attach, no master (ssh handshake + askpass) | 8 | 684.1 | 802.4 | 802.4 |
| RPC round trip (harness.list), back to back | 50 | 17.7 | 20.3 | 21.4 |
| RPC round trip (harness.list), spaced 25 ms | 50 | 0.6 | 3.6 | 3.9 |
| approval reply, idle connection | 5 | 16.8 | 17.5 | 17.5 |
| approval -> request.resolved event, idle | 5 | 16.8 | 17.4 | 17.4 |
| approval reply, during 50 MB upload | 15 | 24.4 | 39.8 | 43.0 |
| approval -> request.resolved, during 50 MB upload | 15 | 9.2 | 23.0 | 25.7 |

50 MB upload alone: 1002 ms (52 MB/s). All 15 loaded answers finished while their upload was
still running.

Budgets: cold attach with a live master p95 285 ms vs 1.5 s + 3 RTT (met); approval during a
50 MB upload p95 39.8 ms vs RTT + 50 ms (met).

## Rerun 2026-12-03 (fix pass: approvals spread over the whole upload)

The first run sent every approval 30 ms after its upload started and re-uploaded the same
bytes, so no sample fell in the daemon's hash + compress + single-writer blob commit. The bench
now spreads answer times from the upload's start to 30% past its unloaded duration (golden-ratio
steps) and sends fresh pseudo-random 50 MB per sample. Same devbox, workspace release `tandemd`
(58.8 MB, not the musl build):

| scenario | n | p50 ms | p95 ms | max ms |
|---|---|---|---|---|
| cold attach, live ControlMaster (to Welcome) | 20 | 390.8 | 419.6 | 425.0 |
| reattach, same environment (to Welcome) | 20 | 41.2 | 58.9 | 78.5 |
| RPC round trip (harness.list), spaced 25 ms | 50 | 0.7 | 2.6 | 6.8 |
| approval reply, during 50 MB upload | 25 | 41.3 | 49.1 | **254.9** |
| approval -> request.resolved, during 50 MB upload | 25 | 25.1 | 45.6 | 237.0 |

24 of 25 answers finished while their upload (streaming or blob commit) was still running.
Approval p95 49.1 ms vs RTT + 50 ms: met, but only just, and the max of 255 ms is one answer
that landed during the 50 MB blob commit on the shared SQLite writer: the `request.answer`
commit waits behind it. Open: split large blob writes or give blobs their own writer
connection. Not measured: the desktop path, where the webview hands the whole file to one
`env_upload` invoke (async command, raw body, so it does not hold the main thread, but its IPC
copy time is unmeasured).

## Rerun 2026-12-04 (large blobs stored as files)

Blobs of 1 MiB or more are now written to files off the SQLite writer, so a 50 MB blob no
longer holds the shared writer for one commit (`docs/perf/integration-perf.md` section 4).
Same procedure, workspace release `tandemd`, box at load 40+:

| scenario | n | p50 ms | p95 ms | max ms |
|---|---|---|---|---|
| cold attach, live ControlMaster (to Welcome) | 20 | 485.1 | 518.0 | 531.1 |
| reattach, same environment (to Welcome) | 20 | 30.6 | 42.6 | 44.1 |
| RPC round trip (harness.list), spaced 25 ms | 50 | 0.8 | 1.5 | 3.5 |
| approval reply, during 50 MB upload | 25 | 20.4 | 26.6 | 29.1 |
| approval -> request.resolved, during 50 MB upload | 25 | 3.8 | 11.1 | 20.3 |

All 25 answers were sent while their upload was still running. Approval p95 26.6 ms vs
RTT + 50 ms: met, and the 255 ms outlier is gone.

## Reading the numbers

- **Frame pacing.** The client hands daemon payloads up at most once per 16 ms frame
  (`link::FRAME_INTERVAL`, leading edge: the first payload after a quiet frame goes at once).
  A request sent right after a reply arrives therefore waits for the next frame: that is the
  ~17 ms in the back-to-back and idle-approval rows (the approval is sent as soon as the
  `request.opened` event is seen). The spaced row is the wire round trip.
- **Under upload** the reply waits behind at most a few in-flight 16 KiB Bulk frames plus
  ssh's own channel window; the Control channel is never queued behind the upload in the mux.
- **Loopback hides RTT.** Every ssh step here costs ~0.5 ms of network; on a real link add
  about 2 RTT for the master handshake, 1 per `ssh` invocation over the master (probe, upload,
  attach), and the upload's bytes / bandwidth. Cold attach with a live master is `ssh -G`
  (local), `ssh -O check`, the probe, `tandemd attach --stdio` and Hello/Welcome: about 3 RTT
  over the master, which is what the 1.5 s + 3 RTT budget assumes.
- "Cold attach, live ControlMaster" is an app restart: a new `SshEnvironment` (fresh
  `ssh -G`, `ssh -O check`, probe, installed version matches so no upload) against a running
  master. "Reattach" reuses the environment's cached bootstrap result.
