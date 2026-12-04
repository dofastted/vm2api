# Kubernetes Cluster Deployment & Unified CRAG / CRAGGemini Dispatch

`vm2api` supports running its control plane in Kubernetes and managing both an In-Cluster Kubernetes workspace and multiple external Kubernetes clusters alongside existing SSH VPS nodes.

## Topology

| Target | Control Path | Inference Data Path |
|---|---|---|
| Existing SSH VPS nodes | `ClusterManager` (SSH + Docker Engine API + SFTP) | `kin-slot-gate` (`KSG1` pinned TLS) / SSH `streamlocal` |
| In-Cluster K8S (`mode: in_cluster`) | Namespace-scoped `ServiceAccount` (`deploy/k8s/rbac-control-plane.yaml`) | Direct per-request TCP to Headless Service Pod DNS (`crag-v2 :17880`, `craggemini :17890`) |
| External K8S (`mode: external_gate`) | Pinned TLS 1.3 `kin-k8s-gate` with per-cluster `X-Kin-Gate-Admin-Token` (`/v1/k8s/*`) | Same pinned TLS 1.3 `kin-k8s-gate` with separate `X-Kin-Gate-Dispatch-Token` + kernel `X-Kin-Internal-Token` (`/v1/dispatch/*`) |

## Workload Granularity

- **CRAG (`crag-v2`)**: 1 slot = 1 StatefulSet Pod (`replicas: 1`, Headless Service). Runs with `socket_path: null` (omitting `--gateway-worker`) on TCP `:17880` authenticated by `internal_token`.
- **CRAGGemini (`craggemini`)**: Multi-account StatefulSet shard Pod (`N` accounts/Pod, compatible with `N=1`). Runs with `tcp_listen: "0.0.0.0:17890"` while preserving `<run_dir>/kernel.sock` for host UDS deployments. Each account owns an isolated `0700` `agy_home` and a dedicated `127.0.0.1` `LocalProxyBridge` forwarding strictly through its bound SOCKS5 proxy (no direct fallback).

## Security & Fencing Invariants

1. **Gate Token Separation**: Every external cluster uses distinct `gate_admin_token` (orchestration + Secret ops) and `gate_dispatch_token` (inference streaming). Neither reuses a kernel `internal_token`. The control plane verifies the Gate's leaf certificate SHA-256 fingerprint before transmitting any HTTP bytes or tokens.
2. **PrivateDir & License Mounts**: Kubernetes `Secret` volumes use `..data` symlinks and cannot be mounted directly as `license_dir`. Templates stage license and device files via an `initContainer` into a `tmpfs` `emptyDir` with `0700` directories, `0600` regular files (`nlink == 1`, zero symlinks), and a fixed `/etc/machine-id` view. Signing keys are never rotated and plaintext cores are never bundled into images.
3. **Same-Cluster Seat Recovery (D4)**: On node change, a CRAG slot or Gemini account resumes automatically only when **both** original license/device binding remain valid **and** the prior instance is provably isolated. Node heartbeat timeout, Pod name reuse, or volume mount alone are rejected; unverified seats pause for operator review while sibling valid Gemini accounts on the same shard continue serving.
4. **Single-Active Control Plane (D5)**: Control plane deploys with `replicas: 1` and `strategy: Recreate`. `/readyz` returns `503` until persistent state (`vms/`, `data/`, PostgreSQL) is restored, the previous holder is provably isolated, a monotonic fencing epoch is acquired, and pre-crash in-flight turns are reconciled conservatively.
5. **Dedicated Worker Node Baseline (D6)**: Inference containers run with `privileged: false`. Run `deploy/k8s/node-preflight-check.sh` on dedicated worker nodes to verify unprivileged namespace sandboxing, `memfd_create` sealing, `PrivateDir` constraints, and dual-proxy per-account isolation before applying `vm2api.org/crag-sandbox-verified=true` and `vm2api.org/egress-isolated=true`. Nodes lacking these labels keep workloads unschedulable rather than relaxing policy.

Use the same database, `data` PVC, `vms` PVC, and lease name for each control-plane replacement. Restore the database and both PVCs from the same recovery point before bringing up the controller; a readable empty volume cannot validate a backup. If `/readyz` reports `previous_leader_isolation_unproven`, restore a verified termination record or have the infrastructure operator physically fence the previous node. Only then may the operator set the Node annotation `vm2api.org/node-fenced=true`. An expired lease, force-deleted Pod, or a container restarting under the same Pod UID does not prove isolation. Do not delete the lease row to bypass recovery.

Interrupted client streams are not resumed. Turns without a known terminal outcome count against the concurrency limit of the original CRAG slot or Gemini account until settled; unrelated targets keep serving. Their worker request IDs are not dispatched a second time. The gateway does not reconstruct missing usage or promise idempotency for a new HTTP request with the same payload.

A broken or timed-out connection and a cancellation acknowledgement are not termination evidence. The controller requests cancellation but retains occupied capacity until there is independent terminal evidence; it does not release capacity on a timer.

## Panel API

Admin endpoints under `/api/panel/cluster/k8s` (`super` has read-only access to `GET /api/panel/cluster/k8s` and `GET /api/panel/cluster/k8s/control-plane`):

- `GET /api/panel/cluster/k8s` — List K8S clusters, health, workload counts, and D5 control-plane status
- `POST /api/panel/cluster/k8s/probe` — Probe external Gate TLS certificate SHA-256 fingerprint (no tokens sent) or In-Cluster API health
- `POST /api/panel/cluster/k8s` / `PATCH|DELETE /api/panel/cluster/k8s/:id` — Register, update, or remove a K8S cluster
- `POST /api/panel/cluster/k8s/:id/{health,preflight,drain,revoke}` — Run cluster health check, D6 node preflight, drain workloads, or revoke credentials
- `POST /api/panel/cluster/k8s/:id/crag-slots/:slotId/{reconcile,recovery,drain}` / `DELETE .../crag-slots/:slotId`
- `POST /api/panel/cluster/k8s/:id/gemini-shards/:shardId/{reconcile,recovery,drain}` / `DELETE .../gemini-shards/:shardId`
- `GET|POST /api/panel/cluster/k8s/:id/gemini-shards/:shardId/accounts` / `PATCH|DELETE .../accounts/:accountId`
