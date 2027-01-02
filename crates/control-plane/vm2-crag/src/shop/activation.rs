use super::*;

impl ShopService {
    pub async fn poll_activation(self: &Arc<Self>) -> ShopResult<()> {
        if !self.cfg.activation_enabled {
            return Ok(());
        }
        let Ok(_g) = self.processing.try_lock() else {
            return Ok(());
        };
        let now = self.now_s();
        let Some(row) = self
            .repo
            .next_activation(&self.cfg.owner_prefix, now)
            .await?
        else {
            return Ok(());
        };
        let Some(next_at) = row.activation_next_at else {
            return Ok(());
        };
        let lease = now + ACTIVATION_LEASE;
        if self.repo.take_lease(&row.order_id, next_at, lease).await? == 0 {
            return Ok(());
        }
        let _lock = self.order_lock(format!("order:{}", row.order_id)).await;
        let delay = 300i64.min(5 * 2i64.pow(row.activation_attempts.clamp(0, 6) as u32));
        let deadline = row.activation_deadline.unwrap_or(0);
        let next_retry = |me: &Self| {
            let n = me.now_s();
            if n >= deadline {
                None
            } else {
                Some((n + delay).min(deadline))
            }
        };
        if now >= deadline {
            self.repo.finish_lease(&row.order_id, lease, None).await?;
            return Ok(());
        }
        let result = self.activate_leased(&row, lease).await;
        match result {
            Ok(()) => {
                self.invalidate_access_pass(None);
                Ok(())
            }
            Err(e) if e.code == "shop_activation_superseded" => {
                self.repo
                    .finish_lease(&row.order_id, lease, next_retry(self))
                    .await?;
                Ok(())
            }
            Err(e) => {
                let terminal = is_terminal_activation_error(&e.code)
                    && !(e.code == "auth_forbidden"
                        && e.recovery.as_deref() == Some("unavailable"));
                let (code, recovery, rid) = sanitize_activation_failure(
                    &e.code,
                    e.recovery.as_deref(),
                    e.authority_request_id.as_deref(),
                );
                let next = if terminal { None } else { next_retry(self) };
                self.repo
                    .record_failure(
                        &row.order_id,
                        lease,
                        next,
                        code.as_deref(),
                        recovery.as_deref(),
                        rid.as_deref(),
                    )
                    .await?;
                Ok(())
            }
        }
    }

    async fn check_lease(&self, row: &OrderRow, lease: i64) -> CragResult<()> {
        let current = self
            .repo
            .find(&row.owner, &row.order_id)
            .await
            .map_err(|e| to_crag(e.into()))?;
        if self.now_s() >= lease || current.and_then(|r| r.activation_next_at) != Some(lease) {
            return Err(to_crag(failure(
                409,
                "shop_activation_superseded",
                "Order activation was deferred",
            )));
        }
        Ok(())
    }

    async fn activate_leased(self: &Arc<Self>, row: &OrderRow, lease: i64) -> CragResult<()> {
        if row.status != "fulfilled" {
            let key = self.receipt_key(true).await.map_err(to_crag)?;
            let receipt = receipt::derive_order_receipt(&key, &row.order_id);
            let order = self
                .supplier
                .status(&row.row_ref(), &receipt)
                .await
                .map_err(to_crag)?;
            self.check_lease(row, lease).await?;
            if self
                .reflect(&row.owner, &order)
                .await
                .map_err(to_crag)?
                .status
                != "fulfilled"
            {
                self.repo
                    .finish_lease(&row.order_id, lease, {
                        let n = self.now_s();
                        let deadline = row.activation_deadline.unwrap_or(0);
                        let delay =
                            300i64.min(5 * 2i64.pow(row.activation_attempts.clamp(0, 6) as u32));
                        if n >= deadline {
                            None
                        } else {
                            Some((n + delay).min(deadline))
                        }
                    })
                    .await
                    .map_err(|e| to_crag(e.into()))?;
                return Ok(());
            }
        }
        let authorize: AsyncCheck = {
            let me = Arc::clone(self);
            let r = row.clone();
            Arc::new(move || {
                let me = Arc::clone(&me);
                let r = r.clone();
                Box::pin(async move {
                    me.check_lease(&r, lease).await?;
                    me.require_activation_admin(Some(&r.owner)).map_err(to_crag)
                })
            })
        };
        authorize().await?;
        let claim: AsyncClaim = {
            let me = Arc::clone(self);
            let r = row.clone();
            Arc::new(move || {
                let me = Arc::clone(&me);
                let r = r.clone();
                Box::pin(async move {
                    me.check_lease(&r, lease).await?;
                    let key = me.receipt_key(false).await.map_err(to_crag)?;
                    let receipt = receipt::derive_order_receipt(&key, &r.order_id);
                    me.supplier
                        .claim(&r.row_ref(), &receipt)
                        .await
                        .map_err(to_crag)
                })
            })
        };
        let on_redeemed: AsyncCheck = {
            let me = Arc::clone(self);
            let r = row.clone();
            Arc::new(move || {
                let me = Arc::clone(&me);
                let r = r.clone();
                Box::pin(async move {
                    me.check_lease(&r, lease).await?;
                    me.repo
                        .mark_phase_redeemed(&r.order_id)
                        .await
                        .map_err(|e| to_crag(e.into()))?;
                    Ok(())
                })
            })
        };
        self.sub
            .activate_order(ActivateOrder {
                order_id: Some(row.order_id.clone()),
                vm_id: row.activation_vm_id.clone().unwrap_or_default(),
                fingerprint: row.activation_fingerprint.clone().unwrap_or_default(),
                redeemed: row.activation_phase == "redeemed",
                authorize: Some(authorize),
                claim,
                on_redeemed: Some(on_redeemed),
            })
            .await?;
        self.check_lease(row, lease).await?;
        self.repo
            .mark_phase_active(&row.order_id)
            .await
            .map_err(|e| to_crag(e.into()))?;
        Ok(())
    }
}
