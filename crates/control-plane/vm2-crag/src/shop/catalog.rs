use super::*;

impl ShopService {
    async fn hydrate_catalog(&self) {
        if self.caches().hydrated {
            return;
        }
        let raw = self
            .repo
            .setting(&self.cfg.catalog_cache_key)
            .await
            .ok()
            .flatten();
        let mut c = self.caches();
        c.hydrated = true;
        let Some(raw) = raw else { return };
        let Some(parsed) = js::parse(&raw) else {
            return;
        };
        let Some(obj) = parsed.as_object() else {
            return;
        };
        for scope in ["public", "pilot"] {
            let Some(saved) = obj.get(scope).and_then(Value::as_object) else {
                continue;
            };
            let Some(catalog) = saved.get("catalog").filter(|c| is_cached_catalog(c)) else {
                continue;
            };
            if c.catalog.contains_key(scope) {
                continue;
            }
            let hash = catalog_hash(catalog);
            let etag = saved
                .get("etag")
                .and_then(Value::as_str)
                .filter(|e| !e.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("\"{hash}\""));
            let fetched_at = saved
                .get("fetched_at")
                .and_then(Value::as_f64)
                .map(|f| f as i64)
                .unwrap_or(0);
            c.catalog.insert(
                scope,
                CatalogEntry {
                    catalog: catalog.clone(),
                    hash,
                    etag,
                    fetched_at,
                    checked_at: 0,
                },
            );
        }
    }

    async fn persist_catalog(&self) {
        let snapshot = {
            let c = self.caches();
            let mut m = Map::new();
            for scope in ["public", "pilot"] {
                if let Some(e) = c.catalog.get(scope) {
                    m.insert(
                        scope.into(),
                        serde_json::json!({ "catalog": e.catalog, "hash": e.hash, "etag": e.etag, "fetched_at": e.fetched_at }),
                    );
                }
            }
            Value::Object(m)
        };
        let iso = iso_millis(self.env.now_ms());
        let _ = self
            .repo
            .put_setting(&self.cfg.catalog_cache_key, &js::stringify(&snapshot), &iso)
            .await;
    }

    async fn revalidate_catalog(
        &self,
        scope: &'static str,
        force: bool,
    ) -> ShopResult<CatalogEntry> {
        self.hydrate_catalog().await;
        let _flight = self.catalog_flight.lock().await;
        let existing = self.caches().catalog.get(scope).cloned();
        if !force {
            if let Some(e) = &existing {
                if e.checked_at > 0
                    && self.env.now_ms() - e.checked_at < CATALOG_REVALIDATE_COOLDOWN_MS
                {
                    return Ok(e.clone());
                }
            }
        }
        let if_none_match = existing.as_ref().map(|e| {
            if e.etag.is_empty() {
                format!("\"{}\"", e.hash)
            } else {
                e.etag.clone()
            }
        });
        let reply = self
            .supplier
            .fetch_plans(scope == "pilot", if_none_match.as_deref())
            .await?;
        let now = self.env.now_ms();
        match (reply, existing) {
            (PlansReply::NotModified { etag }, Some(e)) => {
                let next = etag.unwrap_or_else(|| e.etag.clone());
                let changed = next != e.etag;
                let updated = CatalogEntry {
                    etag: next,
                    checked_at: now,
                    ..e
                };
                self.caches().catalog.insert(scope, updated.clone());
                if changed {
                    self.persist_catalog().await;
                }
                Ok(updated)
            }
            (PlansReply::NotModified { .. }, None) => Err(supplier::invalid_reply()),
            (PlansReply::Ok { catalog, etag }, existing) => {
                let hash = catalog_hash(&catalog);
                let next = etag.unwrap_or_else(|| format!("\"{hash}\""));
                if let Some(e) = existing.filter(|e| e.hash == hash) {
                    let changed = next != e.etag;
                    let updated = CatalogEntry {
                        etag: next,
                        checked_at: now,
                        ..e
                    };
                    self.caches().catalog.insert(scope, updated.clone());
                    if changed {
                        self.persist_catalog().await;
                    }
                    return Ok(updated);
                }
                let updated = CatalogEntry {
                    catalog,
                    hash,
                    etag: next,
                    fetched_at: now,
                    checked_at: now,
                };
                self.caches().catalog.insert(scope, updated.clone());
                self.persist_catalog().await;
                Ok(updated)
            }
        }
    }

    async fn resolve_catalog(
        self: &Arc<Self>,
        allow_pilot: bool,
        force: bool,
    ) -> ShopResult<(CatalogEntry, bool, &'static str)> {
        let scope = Self::scope_name(allow_pilot);
        let now = self.env.now_ms();
        let ttl = self.cfg.catalog_cache_ttl_ms;
        let local = self.caches().catalog.get(scope).cloned();
        if let Some(l) = &local {
            if !force && l.checked_at > 0 && (now - l.checked_at).max(0) < ttl {
                return Ok((l.clone(), false, "hit"));
            }
        }
        self.hydrate_catalog().await;
        let cached = self.caches().catalog.get(scope).cloned();
        if let Some(c) = cached.clone() {
            if !force {
                if c.checked_at <= 0 || (self.env.now_ms() - c.checked_at).max(0) >= ttl {
                    let me = Arc::clone(self);
                    tokio::spawn(async move {
                        let _ = me.revalidate_catalog(scope, false).await;
                    });
                    return Ok((c, false, "stale"));
                }
                return Ok((c, false, "hit"));
            }
            return match self.revalidate_catalog(scope, true).await {
                Ok(e) => Ok((e, false, "bypass")),
                Err(_) => Ok((c, true, "stale")),
            };
        }
        let e = self.revalidate_catalog(scope, force).await?;
        Ok((e, false, if force { "bypass" } else { "miss" }))
    }

    pub(super) async fn serve_plans(
        self: &Arc<Self>,
        req: &ShopRequest,
        allow_pilot: bool,
        mut headers: Vec<(String, String)>,
    ) -> ShopResult<ShopResponse> {
        let force = req.query("refresh") == Some("1");
        let (entry, stale, cache_status) = self.resolve_catalog(allow_pilot, force).await?;
        let etag = format!("\"{}\"", entry.hash);
        headers.retain(|(k, _)| k != "Cache-Control");
        headers.push(("ETag".into(), etag.clone()));
        headers.push(("Cache-Control".into(), "private, no-cache".into()));
        headers.push(("X-Snapshot-Cache".into(), cache_status.into()));
        if etag_matches(req.header("if-none-match"), &entry.hash) {
            return Ok(ShopResponse {
                status: 304,
                headers,
                body: None,
            });
        }
        let client = req.query("hash");
        let data = if client.is_some_and(|h| is_catalog_hash(h) && h == entry.hash) {
            let mut d = serde_json::json!({ "unchanged": true, "catalog_hash": entry.hash });
            if stale {
                d["stale"] = Value::Bool(true);
            }
            d
        } else {
            let mut d = entry.catalog.clone();
            d["catalog_hash"] = Value::String(entry.hash.clone());
            if stale {
                d["stale"] = Value::Bool(true);
            }
            d
        };
        let mut r = ok_body(data);
        r.headers = headers;
        Ok(r)
    }

    pub async fn warm_plans(self: &Arc<Self>) {
        let mut scopes = vec!["public"];
        if self.cfg.pilot_enabled {
            scopes.push("pilot");
        }
        for s in scopes {
            let _ = self.revalidate_catalog(s, false).await;
        }
    }
}

fn is_cached_catalog(v: &Value) -> bool {
    v.get("plans").is_some_and(Value::is_array)
        && v.get("payment_methods").is_some_and(Value::is_array)
}
