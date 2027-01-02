use super::*;

impl ShopService {
    fn unavailable_target() -> ShopError {
        failure(
            409,
            "shop_activation_target_unavailable",
            "The selected CRAG activation target is unavailable",
        )
    }

    async fn pin_target(&self, owner: Option<&str>, vm_id: &str) -> ShopResult<String> {
        self.require_activation_admin(owner)?;
        if !self.cfg.activation_enabled {
            return Err(Self::unavailable_target());
        }
        match self.sub.pin_order_target(vm_id).await {
            Ok(fp) => {
                self.require_activation_admin(owner)?;
                if !crate::subscription::is_digest(&fp) {
                    return Err(Self::unavailable_target());
                }
                Ok(fp)
            }
            Err(e) if is_shop_code(&e.code) => Err(shop_err(&e)),
            Err(e) => Err(host_checkout_error(&e).unwrap_or_else(Self::unavailable_target)),
        }
    }

    async fn reserve(
        &self,
        owner: &str,
        raw_owner: Option<&str>,
        input: &CreateInput,
        purchase_json: &str,
        device_host: Option<&str>,
    ) -> ShopResult<(OrderRow, bool)> {
        let mut row = self.repo.find_by_request(owner, &input.request_id).await?;
        let mut existing = true;
        if row.is_none() {
            let fingerprint = match &input.vm_id {
                Some(id) => Some(self.pin_target(raw_owner, id).await?),
                None => None,
            };
            let now = self.now_s();
            let n = NewOrder {
                order_id: self.env.random_uuid(),
                owner: owner.into(),
                request_id: input.request_id.clone(),
                sku: input.sku.clone(),
                payment_method: input.payment_method.clone(),
                reserved_at: now,
                purchase_json: purchase_json.into(),
                expected_amount_minor: input.expected_amount_minor,
                activation_vm_id: input.vm_id.clone(),
                activation_next_at: fingerprint.as_ref().map(|_| now),
                activation_deadline: fingerprint.as_ref().map(|_| now + ACTIVATION_WINDOW),
                activation_fingerprint: fingerprint,
                device_host: device_host.map(str::to_string),
            };
            existing = !self.repo.insert(&n).await?;
            row = self.repo.find_by_request(owner, &input.request_id).await?;
        }
        let Some(row) = row else {
            return Err(missing_order());
        };
        let stored_purchase = row
            .purchase_json
            .clone()
            .unwrap_or_else(|| js::stringify(&serde_json::json!({ "sku": row.sku })));
        if row.sku != input.sku
            || row.payment_method != input.payment_method
            || stored_purchase != purchase_json
            || row.expected_amount_minor != input.expected_amount_minor
            || row.activation_vm_id != input.vm_id
        {
            return Err(failure(
                409,
                "shop_request_conflict",
                "Request ID already used for different order input",
            ));
        }
        Ok((row, existing))
    }

    pub(super) async fn create(
        self: &Arc<Self>,
        req: &ShopRequest,
        owner: &str,
        raw_owner: Option<&str>,
        device: bool,
        host_id: Option<&str>,
    ) -> ShopResult<ShopResponse> {
        let input = create_input(&self.read_input(req, false).await?)?;
        if !self.cfg.owner_prefix.is_empty() && input.vm_id.is_some() {
            return Err(bad_body());
        }
        if device && (input.sku == "renewal" || input.vm_id.is_some()) {
            return Err(failure(
                403,
                "shop_admin_required",
                "Device checkout only supports new host subscriptions",
            ));
        }
        if input.sku == "renewal" {
            self.require_admin(req)?;
        }
        if input.vm_id.is_some() {
            self.require_activation_admin(raw_owner)?;
        }
        let key = self.receipt_key(false).await?;
        let mut selection = input.purchase.clone();
        let coupon = selection.shift_remove("coupon");
        if let Some(Value::String(c)) = coupon {
            selection.insert(
                "coupon_digest".into(),
                Value::String(receipt::coupon_digest(&key, &c)),
            );
        }
        let purchase_json = js::stringify(&Value::Object(selection));
        let _guard = self
            .order_lock(format!("req:{owner}\u{0}{}", input.request_id))
            .await;
        let (row, existing) = self
            .reserve(
                owner,
                raw_owner,
                &input,
                &purchase_json,
                if device { host_id } else { None },
            )
            .await?;
        let _order_guard = self.order_lock(format!("order:{}", row.order_id)).await;
        if row.is_closed() {
            return Ok(ok_body(self.project(&row)));
        }
        let receipt = receipt::derive_order_receipt(&key, &row.order_id);
        let allow_pilot = !device;
        if existing && row.dispatch_state != "unsent" {
            match self
                .supplier
                .resume(&row.row_ref(), &receipt, allow_pilot)
                .await
            {
                Ok((order, form)) => return self.create_result(owner, &order, form).await,
                Err(e) => {
                    let still_reserved = self
                        .repo
                        .find(owner, &row.order_id)
                        .await?
                        .is_some_and(|r| r.status == "reserved");
                    if e.code != "shop_order_not_found" || !still_reserved {
                        return Err(e);
                    }
                }
            }
        }
        let locked_renewal = row.sku == "renewal" && input.purchase.contains_key("renew_order_id");
        let needs_host = locked_renewal
            || row.sku == "access_pass"
            || input.purchase.get("include_access_pass") == Some(&Value::Bool(true));
        let direct = if needs_host {
            Some(self.device_identity()?)
        } else if row.activation_vm_id.is_none() {
            if device {
                host_id.map(str::to_string)
            } else {
                self.try_host_id()
            }
        } else {
            None
        };
        let mut supplier_purchase = input.purchase.clone();
        if let Some(h) = direct {
            supplier_purchase.insert("host_id".into(), Value::String(h));
        }
        let proof = if locked_renewal {
            None
        } else {
            self.renewal_proof(req, &row.sku).await?
        };
        if let Some(expected) = row.expected_amount_minor {
            let quote = self
                .supplier
                .quote(&supplier_purchase, proof.as_deref(), allow_pilot)
                .await?;
            if quote.get("amount_minor").and_then(js::safe_int) != Some(expected) {
                return Err(failure(
                    409,
                    "shop_price_changed",
                    "Price changed; request a new quote and use a new request ID",
                ));
            }
        }
        if let Some(vm) = &row.activation_vm_id {
            if Some(self.pin_target(raw_owner, vm).await?) != row.activation_fingerprint {
                return Err(Self::unavailable_target());
            }
        }
        if self.repo.mark_submitted(owner, &row.order_id).await? == 0 {
            let r = self
                .repo
                .find(owner, &row.order_id)
                .await?
                .ok_or_else(missing_order)?;
            return Ok(ok_body(self.project(&r)));
        }
        let (order, form) = self
            .supplier
            .create(
                &row.row_ref(),
                &receipt,
                proof.as_deref(),
                &supplier_purchase,
                allow_pilot,
            )
            .await?;
        self.create_result(owner, &order, form).await
    }

    async fn create_result(
        &self,
        owner: &str,
        order: &Map<String, Value>,
        form: Option<Value>,
    ) -> ShopResult<ShopResponse> {
        let reflected = self.reflect(owner, order).await?;
        let current = self.sync_direct_credit(reflected, order, false).await?;
        let form = if current.status == "pending" {
            form
        } else {
            None
        };
        Ok(ok_body(merge_form(self.project(&current), form)))
    }
}
