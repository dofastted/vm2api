use super::*;

impl ShopSubscription for crate::subscription::HostSubscription {
    fn purchase_device_id(&self) -> CragResult<String> {
        self.identity()
    }
    fn status(&self) -> BoxFut<'_, CragResult<Value>> {
        Box::pin(async move { Ok(crate::subscription::HostSubscription::status(self).await) })
    }
    fn sync_credit(&self) -> BoxFut<'_, CragResult<()>> {
        Box::pin(crate::subscription::HostSubscription::sync_credit(self))
    }
    fn renewal_proof(&self) -> BoxFut<'_, CragResult<String>> {
        Box::pin(crate::subscription::HostSubscription::renewal_proof(self))
    }
    fn pin_order_target<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, CragResult<String>> {
        Box::pin(crate::subscription::HostSubscription::pin_order_target(
            self, vm_id,
        ))
    }
    fn list_order_targets(&self) -> Option<BoxFut<'_, CragResult<Vec<String>>>> {
        Some(Box::pin(
            crate::subscription::HostSubscription::list_order_targets(self),
        ))
    }
    fn slots_summary(&self) -> Option<BoxFut<'_, CragResult<Value>>> {
        Some(Box::pin(
            crate::subscription::HostSubscription::slots_summary(self),
        ))
    }
    fn is_redemption_applied(&self, host_id: &str, digest: &str) -> CragResult<bool> {
        crate::subscription::HostSubscription::is_redemption_applied(self, host_id, digest)
    }
    fn redeem_device_order<'a>(
        &'a self,
        host_id: &'a str,
        voucher: &'a str,
        order_id: &'a str,
    ) -> BoxFut<'a, CragResult<()>> {
        Box::pin(crate::subscription::HostSubscription::redeem_device_order(
            self,
            host_id,
            voucher,
            Some(order_id),
        ))
    }
    fn redeem_renewal<'a>(&'a self, voucher: &'a str) -> BoxFut<'a, CragResult<Value>> {
        Box::pin(async move {
            Ok(self
                .redeem(voucher, true, None, None)
                .await?
                .unwrap_or(Value::Null))
        })
    }
    fn activate_order(&self, req: ActivateOrder) -> BoxFut<'_, CragResult<Value>> {
        Box::pin(async move {
            let bound = crate::subscription::HostSubscription::activate_order(
                self,
                crate::subscription::redeem::OrderActivation {
                    order_id: req.order_id,
                    vm_id: req.vm_id,
                    fingerprint: req.fingerprint,
                    redeemed: req.redeemed,
                    authorize: req.authorize,
                    claim: req.claim,
                    on_redeemed: req.on_redeemed,
                },
            )
            .await?;
            Ok(serde_json::json!({ "seat": bound.seat, "activated": bound.activated.map(|l| l.0) }))
        })
    }
}
