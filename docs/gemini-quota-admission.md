# Gemini account quota admission

Gemini scheduling consumes the host account snapshot used by the panel: both `account.quotas` (per model) and `account.quota_groups[].windows` (shared buckets). A numeric `remaining_fraction: 0` excludes the account for the applicable model while its reset is in the future or unknown. Either the five-hour or weekly window can block admission.

The model catalog determines the quota group. Window IDs `gemini-5h` / `gemini-weekly` apply to Gemini, including Argon; `gemini-argon-wtu-5h` / `gemini-argon-wtu-weekly` additionally constrain Argon. `3p-5h` / `3p-weekly` apply to Claude/GPT. Display names are not identifiers. Per-model entries respect resolved aliases and effort variants; a base-model limit applies to its variants.

Missing, null, invalid quota values and unrecognized window IDs are unknown and do not independently block admission. A known zero without a valid reset remains blocked for that bucket until refreshed data permits it. A past reset expires that zero signal; positive refreshed quota also restores eligibility. Existing health, license, manual-disable, tenant and key restrictions still apply. This does not change the account's overall `schedulable` switch or clear cooldowns.

The Gemini request entry filters candidates before acquiring a lease. If every authorized, capable candidate is exhausted, it returns HTTP 429 `gemini_quota_exhausted` with zero upstream attempts. It never falls back to dispatching depleted candidates. `Retry-After` is included only when an account has known future reset times for all its exhausted windows: take the latest reset for each account, then the earliest recovery across accounts.

Both host-list discovery and cached-catalog bootstrap preserve only quota windows, per-model quotas and model catalog metadata in the environment projection. Account identity and credentials are not forwarded.

The Node M3 bridge independently intersects every acquire/switch request's `allowed_node_keys` with quota eligibility from the latest available account snapshot, including supplied API scopes. Rust enforces that intersection through its existing admission gate. This uses model-scoped candidate restrictions rather than node-wide quota telemetry, preserving other providers on the same account. An empty eligible set is represented by a nonmatching sentinel, since Rust treats an empty list as unrestricted.

After Rust grants an acquire or switch lease, the bridge checks the selected account against the latest snapshot again. If the quota became exhausted while the request waited, it releases the lease as aborted and returns `gemini_quota_exhausted` before exposing it to inference. This rejection does not create a node-wide cooldown.

This relies on host snapshot freshness; it does not infer quota from response text or make additional upstream calls. New quota consumption cannot be detected until the host snapshot or a structured upstream quota error reports it.

Same-account retries retain a lease, so every inference iteration also rechecks the latest host quota projection before incrementing the attempt count. A newly exhausted bucket releases that lease as aborted and returns a quota error; refreshed positive quota, unknown quota and expired reset times remain eligible. This adds no provider requests or node-wide cooldown.

When upstream itself rejects a request with a quota 429, including account-level wording such as `Individual quota reached` or a weekly or plan limit, the Node failure report scopes `cooldown_scope` to the request's quota group (`group:gemini`, `group:gemini-argon-wtu` or `group:3p`). Rust then cools only that group (Argon requests also honor `group:gemini`), so a depleted third-party bucket does not block Gemini models on the same account. The report falls back to `*`, a node-wide cooldown, only when the request's group cannot be determined.
