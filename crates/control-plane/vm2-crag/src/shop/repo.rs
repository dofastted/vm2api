//! `crag_shop_orders` repository: every statement `admin/crag-shop.mjs` runs, with Node's
//! predicates. The predicates are the optimistic concurrency of the order state machine
//! (compare-and-set on `closed_at`, `dispatch_state`, `activation_next_at` — the activation lease
//! —, `redemption_sha256`); the table has no version column and gains none (Node must keep
//! reading it during the rollback window).

use super::supplier::ShopError;
use deadpool_postgres::Pool;
use serde_json::{Map, Value};
use tokio_postgres::Row;

/// One `crag_shop_orders` row.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OrderRow {
    pub order_id: String,
    pub owner: String,
    pub request_id: String,
    pub sku: String,
    pub payment_method: String,
    pub reserved_at: i64,
    pub status: String,
    pub created_at: Option<i64>,
    pub term: Option<String>,
    pub amount_minor: Option<i64>,
    pub slot_limit: Option<String>,
    pub purchase_json: Option<String>,
    pub expected_amount_minor: Option<i64>,
    pub months: Option<i32>,
    pub subtotal_minor: Option<i64>,
    pub discount_minor: Option<i64>,
    pub remaining: Option<i64>,
    pub renewable: Option<i32>,
    pub activation_vm_id: Option<String>,
    pub activation_fingerprint: Option<String>,
    pub activation_phase: String,
    pub activation_next_at: Option<i64>,
    pub activation_deadline: Option<i64>,
    pub activation_attempts: i32,
    pub dispatch_state: String,
    pub closed_at: Option<i64>,
    pub redemption_sha256: Option<String>,
    pub device_host: Option<String>,
    pub activation_error_code: Option<String>,
    pub activation_error_recovery: Option<String>,
    pub activation_request_id: Option<String>,
}

impl OrderRow {
    pub fn from_row(r: &Row) -> Self {
        Self {
            order_id: r.get("order_id"),
            owner: r.get("owner"),
            request_id: r.get("request_id"),
            sku: r.get("sku"),
            payment_method: r.get("payment_method"),
            reserved_at: r.get("reserved_at"),
            status: r.get("status"),
            created_at: r.get("created_at"),
            term: r.get("term"),
            amount_minor: r.get("amount_minor"),
            slot_limit: r.get("slot_limit"),
            purchase_json: r.get("purchase_json"),
            expected_amount_minor: r.get("expected_amount_minor"),
            months: r.get("months"),
            subtotal_minor: r.get("subtotal_minor"),
            discount_minor: r.get("discount_minor"),
            remaining: r.get("remaining"),
            renewable: r.get("renewable"),
            activation_vm_id: r.get("activation_vm_id"),
            activation_fingerprint: r.get("activation_fingerprint"),
            activation_phase: r.get("activation_phase"),
            activation_next_at: r.get("activation_next_at"),
            activation_deadline: r.get("activation_deadline"),
            activation_attempts: r.get("activation_attempts"),
            dispatch_state: r.get("dispatch_state"),
            closed_at: r.get("closed_at"),
            redemption_sha256: r.get("redemption_sha256"),
            device_host: r.get("device_host"),
            activation_error_code: r.get("activation_error_code"),
            activation_error_recovery: r.get("activation_error_recovery"),
            activation_request_id: r.get("activation_request_id"),
        }
    }

    /// `isClosed(row)`.
    pub fn is_closed(&self) -> bool {
        self.closed_at.is_some() || self.dispatch_state == "cancelled"
    }

    pub fn row_ref(&self) -> super::supplier::RowRef {
        super::supplier::RowRef {
            order_id: self.order_id.clone(),
            sku: self.sku.clone(),
            payment_method: self.payment_method.clone(),
            purchase_json: self.purchase_json.clone(),
            expected_amount_minor: self.expected_amount_minor,
        }
    }
}

/// Store failures surface as the handler's catch-all 503 `shop_unavailable` (as in Node),
/// except the unique-violation case `recover` maps itself.
#[derive(Debug, thiserror::Error)]
pub enum RepoError {
    #[error("pool: {0}")]
    Pool(String),
    #[error("sql: {0}")]
    Sql(#[from] tokio_postgres::Error),
}

impl RepoError {
    pub fn is_unique_violation(&self) -> bool {
        matches!(self, RepoError::Sql(e) if e.code() == Some(&tokio_postgres::error::SqlState::UNIQUE_VIOLATION))
    }
}

impl From<RepoError> for ShopError {
    fn from(e: RepoError) -> Self {
        tracing::warn!(target: "crag-shop", error = %e, "crag_shop_orders statement failed");
        ShopError::new(
            503,
            "shop_unavailable",
            "CRAG shop unavailable; try again later",
        )
    }
}

pub type RepoResult<T> = Result<T, RepoError>;

/// The fields `reflectOrder` writes from a supplier order.
#[derive(Clone, Debug, Default)]
pub struct Reflect {
    pub state_rank: i32,
    pub status: String,
    pub created_at: i64,
    pub term: String,
    pub amount_minor: i64,
    pub slot_limit: String,
    pub months: Option<i32>,
    pub subtotal_minor: Option<i64>,
    pub discount_minor: Option<i64>,
    pub remaining: Option<i64>,
    pub renewable: Option<i32>,
}

/// Insert of `reserve()`.
#[derive(Clone, Debug, Default)]
pub struct NewOrder {
    pub order_id: String,
    pub owner: String,
    pub request_id: String,
    pub sku: String,
    pub payment_method: String,
    pub reserved_at: i64,
    pub purchase_json: String,
    pub expected_amount_minor: Option<i64>,
    pub activation_vm_id: Option<String>,
    pub activation_fingerprint: Option<String>,
    pub activation_next_at: Option<i64>,
    pub activation_deadline: Option<i64>,
    pub device_host: Option<String>,
}

#[derive(Clone)]
pub struct ShopRepo {
    pool: Pool,
}

impl std::fmt::Debug for ShopRepo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ShopRepo")
    }
}

impl ShopRepo {
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }

    /// Borrow the shared PostgreSQL pool from `vm2-store::Store` (which reuses
    /// `gateway_store::GatewayStore`'s single `deadpool_postgres::Pool`).
    pub fn from_store(store: &vm2_store::Store) -> Self {
        Self::from_db(store.db())
    }

    /// Borrow the shared PostgreSQL pool from `vm2-store::pool::Db`.
    pub fn from_db(db: &vm2_store::pool::Db) -> Self {
        Self {
            pool: db.pool(vm2_store::pool::PoolRole::Write).clone(),
        }
    }

    async fn conn(&self) -> RepoResult<deadpool_postgres::Object> {
        self.pool
            .get()
            .await
            .map_err(|e| RepoError::Pool(e.to_string()))
    }

    pub async fn find(&self, owner: &str, order_id: &str) -> RepoResult<Option<OrderRow>> {
        let c = self.conn().await?;
        let r = c
            .query_opt(
                "SELECT * FROM crag_shop_orders WHERE owner = $1 AND order_id = $2",
                &[&owner, &order_id],
            )
            .await?;
        Ok(r.as_ref().map(OrderRow::from_row))
    }

    pub async fn find_by_id(&self, order_id: &str) -> RepoResult<Option<OrderRow>> {
        let c = self.conn().await?;
        let r = c
            .query_opt(
                "SELECT * FROM crag_shop_orders WHERE order_id = $1",
                &[&order_id],
            )
            .await?;
        Ok(r.as_ref().map(OrderRow::from_row))
    }

    pub async fn find_by_request(
        &self,
        owner: &str,
        request_id: &str,
    ) -> RepoResult<Option<OrderRow>> {
        let c = self.conn().await?;
        let r = c
            .query_opt(
                "SELECT * FROM crag_shop_orders WHERE owner = $1 AND request_id = $2",
                &[&owner, &request_id],
            )
            .await?;
        Ok(r.as_ref().map(OrderRow::from_row))
    }

    pub async fn has_orders(&self) -> RepoResult<bool> {
        let c = self.conn().await?;
        Ok(c.query_opt("SELECT 1 FROM crag_shop_orders LIMIT 1", &[])
            .await?
            .is_some())
    }

    /// `INSERT … ON CONFLICT(owner, request_id) DO NOTHING` → inserted?
    pub async fn insert(&self, n: &NewOrder) -> RepoResult<bool> {
        let c = self.conn().await?;
        let changed = c
            .execute(
                "INSERT INTO crag_shop_orders
                  (order_id, owner, request_id, sku, payment_method, reserved_at, purchase_json, expected_amount_minor,
                   activation_vm_id, activation_fingerprint, activation_next_at, activation_deadline, dispatch_state,
                   device_host)
                  VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, 'unsent', $13)
                  ON CONFLICT (owner, request_id) DO NOTHING",
                &[
                    &n.order_id,
                    &n.owner,
                    &n.request_id,
                    &n.sku,
                    &n.payment_method,
                    &n.reserved_at,
                    &n.purchase_json,
                    &n.expected_amount_minor,
                    &n.activation_vm_id,
                    &n.activation_fingerprint,
                    &n.activation_next_at,
                    &n.activation_deadline,
                    &n.device_host,
                ],
            )
            .await?;
        Ok(changed == 1)
    }

    /// `reflectOrder` update (status never regresses; the snapshot is set once).
    pub async fn reflect(
        &self,
        owner: &str,
        order_id: &str,
        r: &Reflect,
    ) -> RepoResult<Option<OrderRow>> {
        let c = self.conn().await?;
        let row = c
            .query_opt(
                "UPDATE crag_shop_orders SET
                   status = CASE WHEN CASE status WHEN 'pending' THEN 1 WHEN 'paid' THEN 2 WHEN 'fulfilled' THEN 3 ELSE 0 END < $1::integer
                     THEN $2::text ELSE status END,
                   created_at = $3::bigint,
                   term = $4::text,
                   amount_minor = $5::bigint,
                   slot_limit = $6::text,
                   months = COALESCE(months, $7::integer),
                   subtotal_minor = COALESCE(subtotal_minor, $8::bigint),
                   discount_minor = COALESCE(discount_minor, $9::bigint),
                   remaining = COALESCE(remaining, $10::bigint),
                   renewable = COALESCE(renewable, $11::integer)
                 WHERE owner = $12::text AND order_id = $13::text AND (
                   status = 'reserved' OR (
                     created_at = $3::bigint AND term = $4::text AND amount_minor = $5::bigint AND slot_limit = $6::text
                   )
                 ) AND (months IS NULL OR months = COALESCE($7::integer, months))
                   AND (subtotal_minor IS NULL OR subtotal_minor = COALESCE($8::bigint, subtotal_minor))
                   AND (discount_minor IS NULL OR discount_minor = COALESCE($9::bigint, discount_minor))
                 RETURNING *",
                &[
                    &r.state_rank,
                    &r.status,
                    &r.created_at,
                    &r.term,
                    &r.amount_minor,
                    &r.slot_limit,
                    &r.months,
                    &r.subtotal_minor,
                    &r.discount_minor,
                    &r.remaining,
                    &r.renewable,
                    &owner,
                    &order_id,
                ],
            )
            .await?;
        match row {
            Some(r) => Ok(Some(OrderRow::from_row(&r))),
            None => {
                drop(c);
                self.find(owner, order_id).await
            }
        }
    }

    /// `syncDirectCredit`: fulfilled, open, unpinned order → active, once the credited rights are
    /// confirmed on this host. Clears the failure and the retry schedule.
    pub async fn mark_direct_credit_active(
        &self,
        owner: &str,
        order_id: &str,
    ) -> RepoResult<Option<OrderRow>> {
        let c = self.conn().await?;
        let r = c
            .query_opt(
                "UPDATE crag_shop_orders
                 SET activation_phase = 'active',
                     activation_next_at = NULL,
                     activation_error_code = NULL,
                     activation_error_recovery = NULL,
                     activation_request_id = NULL
                 WHERE owner = $1 AND order_id = $2 AND status = 'fulfilled' AND closed_at IS NULL
                 RETURNING *",
                &[&owner, &order_id],
            )
            .await?;
        Ok(r.as_ref().map(OrderRow::from_row))
    }

    /// A direct-credit order whose credited rights did not reach this host: keep it not active,
    /// store why, and when to try again (`next = None`: the retry window is over).
    pub async fn record_credit_failure(
        &self,
        row: &OrderRow,
        next: Option<i64>,
        deadline: i64,
        code: &str,
        recovery: Option<&str>,
        request_id: Option<&str>,
    ) -> RepoResult<Option<OrderRow>> {
        let c = self.conn().await?;
        let r = c
            .query_opt(
                "UPDATE crag_shop_orders
                 SET activation_next_at = $1::bigint,
                     activation_deadline = $2::bigint,
                     activation_attempts = activation_attempts + 1,
                     activation_error_code = $3::text,
                     activation_error_recovery = $4::text,
                     activation_request_id = $5::text
                 WHERE owner = $6 AND order_id = $7 AND closed_at IS NULL AND activation_phase <> 'active'
                 RETURNING *",
                &[
                    &next,
                    &deadline,
                    &code,
                    &recovery,
                    &request_id,
                    &row.owner,
                    &row.order_id,
                ],
            )
            .await?;
        Ok(r.as_ref().map(OrderRow::from_row))
    }

    /// Next unpinned order whose payment / credit still has to be checked: a due retry, or an
    /// order placed since `since` that was never scheduled. Voucher orders (an associated
    /// redemption) follow their own path.
    pub async fn next_credit(
        &self,
        owner_prefix: &str,
        now: i64,
        since: i64,
    ) -> RepoResult<Option<OrderRow>> {
        let (clause, like) = Self::owner_filter(owner_prefix);
        let sql = format!(
            "SELECT * FROM crag_shop_orders
             WHERE dispatch_state = 'submitted' AND activation_vm_id IS NULL
               AND closed_at IS NULL AND activation_phase <> 'active'
               AND redemption_sha256 IS NULL
               AND {clause}
               AND (activation_next_at <= $2
                    OR (activation_next_at IS NULL AND activation_deadline IS NULL AND reserved_at > $3))
             ORDER BY COALESCE(activation_next_at, reserved_at), order_id LIMIT 1"
        );
        let c = self.conn().await?;
        let r = c.query_opt(&sql, &[&like, &now, &since]).await?;
        Ok(r.as_ref().map(OrderRow::from_row))
    }

    /// Lease one unpinned order for a credit check (CAS on `activation_next_at`).
    pub async fn take_credit_lease(
        &self,
        row: &OrderRow,
        lease: i64,
        deadline: i64,
    ) -> RepoResult<u64> {
        let c = self.conn().await?;
        Ok(c
            .execute(
                "UPDATE crag_shop_orders
                 SET activation_next_at = $1::bigint, activation_deadline = COALESCE(activation_deadline, $2::bigint)
                 WHERE order_id = $3 AND activation_next_at IS NOT DISTINCT FROM $4::bigint
                   AND closed_at IS NULL AND activation_phase <> 'active'",
                &[&lease, &deadline, &row.order_id, &row.activation_next_at],
            )
            .await?)
    }

    /// Manual retry of an unpinned order: a fresh retry window. The last failure stays visible
    /// until a sync succeeds.
    pub async fn rearm_credit(
        &self,
        row: &OrderRow,
        now: i64,
        deadline: i64,
    ) -> RepoResult<Option<OrderRow>> {
        let c = self.conn().await?;
        let r = c
            .query_opt(
                "UPDATE crag_shop_orders
                 SET activation_next_at = $1::bigint, activation_deadline = $2::bigint, activation_attempts = 0
                 WHERE owner = $3 AND order_id = $4 AND closed_at IS NULL AND activation_phase <> 'active'
                 RETURNING *",
                &[&now, &deadline, &row.owner, &row.order_id],
            )
            .await?;
        Ok(r.as_ref().map(OrderRow::from_row))
    }

    /// `recoverDeviceOrder` re-bind (CAS on the previous owner).
    pub async fn rebind_owner(
        &self,
        order_id: &str,
        previous_owner: &str,
        owner: &str,
        host: &str,
    ) -> RepoResult<u64> {
        let c = self.conn().await?;
        Ok(c
            .execute(
                "UPDATE crag_shop_orders SET owner = $1, device_host = $2 WHERE order_id = $3 AND owner = $4",
                &[&owner, &host, &order_id, &previous_owner],
            )
            .await?)
    }

    /// Device reconcile: mark active when the redemption receipt confirms it (batched).
    pub async fn mark_redeemed_active(
        &self,
        items: &[(String, String, String)],
    ) -> RepoResult<Vec<OrderRow>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let owners: Vec<&str> = items.iter().map(|i| i.0.as_str()).collect();
        let ids: Vec<&str> = items.iter().map(|i| i.1.as_str()).collect();
        let digests: Vec<&str> = items.iter().map(|i| i.2.as_str()).collect();
        let c = self.conn().await?;
        let rows = c
            .query(
                "UPDATE crag_shop_orders AS o
                 SET activation_phase = 'active'
                 FROM UNNEST($1::text[], $2::text[], $3::text[]) AS u(owner, order_id, redemption_sha256)
                 WHERE o.owner = u.owner
                   AND o.order_id = u.order_id
                   AND o.redemption_sha256 = u.redemption_sha256
                   AND o.status = 'fulfilled'
                   AND o.closed_at IS NULL
                 RETURNING o.*",
                &[&owners, &ids, &digests],
            )
            .await?;
        Ok(rows.iter().map(OrderRow::from_row).collect())
    }

    pub async fn find_many(&self, owner: &str, ids: &[String]) -> RepoResult<Vec<OrderRow>> {
        let c = self.conn().await?;
        let rows = c
            .query(
                "SELECT * FROM crag_shop_orders WHERE owner = $1 AND order_id = ANY($2::text[])",
                &[&owner, &ids],
            )
            .await?;
        Ok(rows.iter().map(OrderRow::from_row).collect())
    }

    pub async fn list(&self, owner: &str, limit: i64, offset: i64) -> RepoResult<Vec<OrderRow>> {
        let c = self.conn().await?;
        let rows = c
            .query(
                "SELECT * FROM crag_shop_orders WHERE owner = $1
                 ORDER BY reserved_at DESC, order_id DESC LIMIT $2 OFFSET $3",
                &[&owner, &limit, &offset],
            )
            .await?;
        Ok(rows.iter().map(OrderRow::from_row).collect())
    }

    /// `create`: `unsent` → `submitted` unless closed / cancelled.
    pub async fn mark_submitted(&self, owner: &str, order_id: &str) -> RepoResult<u64> {
        let c = self.conn().await?;
        Ok(c
            .execute(
                "UPDATE crag_shop_orders SET dispatch_state = 'submitted'
                 WHERE owner = $1 AND order_id = $2 AND closed_at IS NULL AND dispatch_state <> 'cancelled'",
                &[&owner, &order_id],
            )
            .await?)
    }

    /// `cancel`: close an open order once.
    pub async fn close(&self, owner: &str, order_id: &str, now: i64) -> RepoResult<u64> {
        let c = self.conn().await?;
        Ok(c.execute(
            "UPDATE crag_shop_orders SET closed_at = $1, activation_next_at = NULL
                 WHERE owner = $2 AND order_id = $3 AND closed_at IS NULL
                   AND dispatch_state IN ('unsent', 'submitted')",
            &[&now, &owner, &order_id],
        )
        .await?)
    }

    /// `apply`: associate the voucher digest (CAS: unset or the same digest).
    pub async fn associate_redemption(
        &self,
        owner: &str,
        order_id: &str,
        digest: &str,
    ) -> RepoResult<u64> {
        let c = self.conn().await?;
        Ok(c
            .execute(
                "UPDATE crag_shop_orders SET redemption_sha256 = $1
                 WHERE owner = $2 AND order_id = $3 AND (redemption_sha256 IS NULL OR redemption_sha256 = $1)",
                &[&digest, &owner, &order_id],
            )
            .await?)
    }

    pub async fn mark_active_by_digest(
        &self,
        owner: &str,
        order_id: &str,
        digest: &str,
    ) -> RepoResult<u64> {
        let c = self.conn().await?;
        Ok(c
            .execute(
                "UPDATE crag_shop_orders SET activation_phase = 'active' WHERE owner = $1 AND order_id = $2 AND redemption_sha256 = $3",
                &[&owner, &order_id, &digest],
            )
            .await?)
    }

    /// `retry-activation` (CAS: only a stopped, not yet active activation).
    pub async fn rearm_activation(
        &self,
        owner: &str,
        order_id: &str,
        now: i64,
        deadline: i64,
    ) -> RepoResult<u64> {
        let c = self.conn().await?;
        Ok(c
            .execute(
                "UPDATE crag_shop_orders
                 SET activation_next_at = $1,
                     activation_deadline = $2,
                     activation_attempts = 0,
                     activation_error_code = NULL,
                     activation_error_recovery = NULL,
                     activation_request_id = NULL
                 WHERE owner = $3 AND order_id = $4 AND activation_next_at IS NULL AND activation_phase <> 'active'",
                &[&now, &deadline, &owner, &order_id],
            )
            .await?)
    }

    pub async fn mark_fulfilled(&self, owner: &str, order_id: &str) -> RepoResult<u64> {
        let c = self.conn().await?;
        Ok(c.execute(
            "UPDATE crag_shop_orders SET status = 'fulfilled' WHERE owner = $1 AND order_id = $2",
            &[&owner, &order_id],
        )
        .await?)
    }

    fn owner_filter(prefix: &str) -> (&'static str, String) {
        if prefix.is_empty() {
            (
                "owner NOT LIKE $1",
                format!("{}%", super::GEMINI_SHOP_OWNER_PREFIX),
            )
        } else {
            ("owner LIKE $1", format!("{prefix}%"))
        }
    }

    /// `pollOrderExpiry` candidate.
    pub async fn next_expired(
        &self,
        owner_prefix: &str,
        cutoff: i64,
    ) -> RepoResult<Option<OrderRow>> {
        let (clause, like) = Self::owner_filter(owner_prefix);
        let sql = format!(
            "SELECT * FROM crag_shop_orders
             WHERE dispatch_state = 'submitted' AND status IN ('reserved', 'pending')
               AND closed_at IS NULL
               AND {clause}
               AND reserved_at IS NOT NULL AND reserved_at <= $2
             ORDER BY reserved_at, order_id LIMIT 1"
        );
        let c = self.conn().await?;
        let r = c.query_opt(&sql, &[&like, &cutoff]).await?;
        Ok(r.as_ref().map(OrderRow::from_row))
    }

    pub async fn expire(&self, order_id: &str, now: i64) -> RepoResult<u64> {
        let c = self.conn().await?;
        Ok(c.execute(
            "UPDATE crag_shop_orders SET closed_at = $1, activation_next_at = NULL
                 WHERE order_id = $2 AND closed_at IS NULL AND dispatch_state = 'submitted'",
            &[&now, &order_id],
        )
        .await?)
    }

    /// `pollActivation` candidate.
    pub async fn next_activation(
        &self,
        owner_prefix: &str,
        now: i64,
    ) -> RepoResult<Option<OrderRow>> {
        let (clause, like) = Self::owner_filter(owner_prefix);
        let sql = format!(
            "SELECT * FROM crag_shop_orders
             WHERE dispatch_state = 'submitted' AND activation_vm_id IS NOT NULL
               AND closed_at IS NULL
               AND {clause}
               AND activation_next_at IS NOT NULL AND activation_next_at <= $2
             ORDER BY activation_next_at, order_id LIMIT 1"
        );
        let c = self.conn().await?;
        let r = c.query_opt(&sql, &[&like, &now]).await?;
        Ok(r.as_ref().map(OrderRow::from_row))
    }

    /// Take the activation lease: CAS on `activation_next_at`.
    pub async fn take_lease(
        &self,
        order_id: &str,
        expected_next_at: i64,
        lease: i64,
    ) -> RepoResult<u64> {
        let c = self.conn().await?;
        Ok(c
            .execute(
                "UPDATE crag_shop_orders SET activation_next_at = $1, activation_attempts = activation_attempts + 1
                 WHERE order_id = $2 AND activation_next_at = $3",
                &[&lease, &order_id, &expected_next_at],
            )
            .await?)
    }

    /// Release the lease to `next` (CAS on the lease).
    pub async fn finish_lease(
        &self,
        order_id: &str,
        lease: i64,
        next: Option<i64>,
    ) -> RepoResult<u64> {
        let c = self.conn().await?;
        Ok(c
            .execute(
                "UPDATE crag_shop_orders SET activation_next_at = $1 WHERE order_id = $2 AND activation_next_at = $3",
                &[&next, &order_id, &lease],
            )
            .await?)
    }

    pub async fn record_failure(
        &self,
        order_id: &str,
        lease: i64,
        next: Option<i64>,
        code: Option<&str>,
        recovery: Option<&str>,
        request_id: Option<&str>,
    ) -> RepoResult<u64> {
        let c = self.conn().await?;
        Ok(c
            .execute(
                "UPDATE crag_shop_orders
                 SET activation_next_at = $1, activation_error_code = $2, activation_error_recovery = $3, activation_request_id = $4
                 WHERE order_id = $5 AND activation_next_at = $6",
                &[&next, &code, &recovery, &request_id, &order_id, &lease],
            )
            .await?)
    }

    pub async fn mark_phase_redeemed(&self, order_id: &str) -> RepoResult<u64> {
        let c = self.conn().await?;
        Ok(c.execute(
            "UPDATE crag_shop_orders
                 SET activation_phase = 'redeemed',
                     activation_error_code = NULL,
                     activation_error_recovery = NULL,
                     activation_request_id = NULL
                 WHERE order_id = $1",
            &[&order_id],
        )
        .await?)
    }

    pub async fn mark_phase_active(&self, order_id: &str) -> RepoResult<u64> {
        let c = self.conn().await?;
        Ok(c.execute(
            "UPDATE crag_shop_orders
                 SET activation_phase = 'active',
                     activation_next_at = NULL,
                     activation_error_code = NULL,
                     activation_error_recovery = NULL,
                     activation_request_id = NULL
                 WHERE order_id = $1",
            &[&order_id],
        )
        .await?)
    }

    pub async fn setting(&self, key: &str) -> RepoResult<Option<String>> {
        let c = self.conn().await?;
        let r = c
            .query_opt("SELECT value FROM settings WHERE key = $1", &[&key])
            .await?;
        Ok(r.map(|r| r.get::<_, String>(0)))
    }

    pub async fn put_setting(&self, key: &str, value: &str, updated_at: &str) -> RepoResult<()> {
        let c = self.conn().await?;
        c.execute(
            "INSERT INTO settings (key, value, updated_at) VALUES ($1, $2, $3)
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
            &[&key, &value, &updated_at],
        )
        .await?;
        Ok(())
    }
}

/// A JSON object view of a row (debug / test dumps).
pub fn row_json(r: &OrderRow) -> Value {
    let mut m = Map::new();
    let s = |v: &Option<String>| v.clone().map(Value::String).unwrap_or(Value::Null);
    let i = |v: Option<i64>| v.map(Value::from).unwrap_or(Value::Null);
    m.insert("order_id".into(), Value::String(r.order_id.clone()));
    m.insert("owner".into(), Value::String(r.owner.clone()));
    m.insert("status".into(), Value::String(r.status.clone()));
    m.insert(
        "dispatch_state".into(),
        Value::String(r.dispatch_state.clone()),
    );
    m.insert(
        "activation_phase".into(),
        Value::String(r.activation_phase.clone()),
    );
    m.insert("activation_next_at".into(), i(r.activation_next_at));
    m.insert("closed_at".into(), i(r.closed_at));
    m.insert("redemption_sha256".into(), s(&r.redemption_sha256));
    Value::Object(m)
}
