use super::*;

impl HealthProbeMonitor {
    async fn probe_vm_model(
        &self,
        policy: &ModelPolicy,
        p: &'static str,
        model: &str,
        pc: &Value,
        started: i64,
    ) {
        let key = canonical_key(policy, p, model);
        if key.is_empty() {
            return;
        }
        let cfg = self.config();
        let targets = select_targets_for_model(
            policy,
            &self.world.list_targets(),
            &cfg,
            p,
            model,
            self.now() as f64,
            self.world.fable_requires_max(),
        );
        if targets.is_empty() {
            self.record_failed(
                policy,
                p,
                model,
                started,
                Value::Null,
                json!(0),
                "no_schedulable_credential",
            );
            return;
        }
        let real = json!({
            "model": model,
            "prompt": if truthy(pc.get("prompt")) { pc["prompt"].clone() } else { json!(DEFAULT_PROMPT) },
            "max_tokens": if truthy(pc.get("max_tokens")) { pc["max_tokens"].clone() } else { n(DEFAULT_MAX_TOKENS) },
            "timeout_ms": if truthy(pc.get("timeout_ms")) { pc["timeout_ms"].clone() } else { n(DEFAULT_TIMEOUT_MS) },
            "outbound_mode": if truthy(pc.get("outbound_mode")) { pc["outbound_mode"].clone() } else { json!("official") },
            "vm_ids": pc.get("vm_ids").cloned().unwrap_or(json!([])),
        });
        let mut last_error: Option<String> = None;
        let mut last_status = json!(0);
        let mut wrote = false;
        for vm in &targets {
            let outcome = self.world.run_chat(vm, &real).await;
            match outcome {
                Ok(r) if r.get("ok").is_some_and(|v| truthy(Some(v))) => {
                    if !wrote {
                        wrote = true;
                        let now = self.now();
                        let body = sanitize_cached_message(
                            r.get("body"),
                            &json!({
                                "text": r.get("text").cloned().unwrap_or(Value::Null),
                                "model": r.get("model").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(model)),
                                "stop_reason": r.get("stop_reason").cloned().unwrap_or(Value::Null),
                                "usage": r.get("usage").cloned().unwrap_or(Value::Null),
                            }),
                        );
                        let snap_model = [body.get("model"), r.get("model")]
                            .iter()
                            .copied()
                            .find(|v| truthy(*v))
                            .flatten()
                            .cloned()
                            .unwrap_or(json!(model));
                        let text = if truthy(r.get("text")) {
                            string(r.get("text"))
                        } else {
                            "ok".into()
                        };
                        let snap = json!({
                            "ok": true,
                            "at": iso_ms(now),
                            "vm_id": r.get("vm_id").filter(|v| truthy(Some(v))).cloned().unwrap_or_else(|| vm["id"].clone()),
                            "model": snap_model,
                            "canonical_model": key,
                            "text": utf16_prefix(&text, 4000),
                            "status": r.get("status").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(200)),
                            "error": null,
                            "duration_ms": (now - started).max(0),
                            "body": body,
                        });
                        self.inner
                            .lock()
                            .states
                            .get_mut(p)
                            .unwrap()
                            .set(key.clone(), snap);
                    }
                    if pc.get("probe_all_slots").is_none_or(|v| !truthy(Some(v))) {
                        return;
                    }
                }
                Ok(r) => {
                    let e = match r.get("error") {
                        Some(Value::Object(o)) if truthy(o.get("message")) => {
                            string(o.get("message"))
                        }
                        Some(v) if truthy(Some(v)) => string(Some(v)),
                        _ => "probe_failed".into(),
                    };
                    last_error = Some(e);
                    last_status = r
                        .get("status")
                        .filter(|v| truthy(Some(v)))
                        .cloned()
                        .unwrap_or(json!(0));
                }
                Err(e) => {
                    last_error = Some(utf16_prefix(&e, 300));
                    last_status = json!(0);
                }
            }
        }
        if wrote {
            return;
        }
        self.record_failed(
            policy,
            p,
            model,
            started,
            targets[0].get("id").cloned().unwrap_or(Value::Null),
            last_status,
            last_error.as_deref().unwrap_or("probe_failed"),
        );
    }

    async fn probe_vm_platform(&self, p: &'static str, single: &str, fallback_default: bool) {
        let policy = self.world.policy();
        let cfg = self.config();
        let pc = platform_cfg(&cfg, p).clone();
        let models = if single.is_empty() {
            let gpt_models = if p == "openai" {
                self.world.gpt_models()
            } else {
                Vec::new()
            };
            resolve_probe_models_with_gpt(&policy, p, &cfg, None, &gpt_models)
        } else {
            vec![single.to_owned()]
        };
        let effective = if !models.is_empty() || !fallback_default {
            models
        } else if p == "anthropic" {
            vec![DEFAULT_ANTHROPIC_MODEL.to_owned()]
        } else {
            Vec::new()
        };
        if single.is_empty() {
            self.inner.lock().states.get_mut(p).unwrap().planned = effective.clone();
            self.prune(&policy, p, &effective);
        }
        for m in &effective {
            let started = self.now();
            self.probe_vm_model(&policy, p, m, &pc, started).await;
        }
    }

    async fn probe_google(&self, single: &str) {
        if !self.world.has_gemini() {
            return;
        }
        let policy = self.world.policy();
        let cfg = self.config();
        let pc = cfg["google"].clone();
        let mut catalog: Option<Value> = None;
        if let Some(res) = self.world.gemini_catalog().await {
            match res {
                Err(e) => {
                    let err = utf16_prefix(
                        if e.is_empty() {
                            "gemini_catalog_failed"
                        } else {
                            &e
                        },
                        300,
                    );
                    let fb = if single.is_empty() {
                        resolve_probe_models(&policy, "google", &cfg, None)
                    } else {
                        vec![single.to_owned()]
                    };
                    let mark = if !fb.is_empty() {
                        fb
                    } else {
                        vec![
                            pc["models"]
                                .get(0)
                                .map(|v| string(Some(v)))
                                .unwrap_or_else(|| "gemini-2.5-flash".into()),
                        ]
                    };
                    if single.is_empty() {
                        self.inner.lock().states.get_mut("google").unwrap().planned = mark.clone();
                    }
                    for m in &mark {
                        self.record_failed(
                            &policy,
                            "google",
                            m,
                            self.now(),
                            Value::Null,
                            json!(0),
                            &err,
                        );
                    }
                    return;
                }
                Ok(c) => {
                    let accounts = c
                        .get("accounts")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if accounts.is_empty() {
                        let marks = if single.is_empty() {
                            resolve_probe_models(&policy, "google", &cfg, Some(&c))
                        } else {
                            vec![single.to_owned()]
                        };
                        let list = if !marks.is_empty() {
                            marks
                        } else {
                            pc["models"]
                                .as_array()
                                .map(|a| a.iter().map(|v| string(Some(v))).collect())
                                .unwrap_or_default()
                        };
                        if single.is_empty() {
                            self.inner.lock().states.get_mut("google").unwrap().planned =
                                list.clone();
                            self.prune(&policy, "google", &list);
                        }
                        for m in &list {
                            self.record_failed(
                                &policy,
                                "google",
                                m,
                                self.now(),
                                Value::Null,
                                json!(0),
                                "no_schedulable_credential",
                            );
                        }
                        return;
                    }
                    catalog = Some(c);
                }
            }
        }
        let models = if single.is_empty() {
            resolve_probe_models(&policy, "google", &cfg, catalog.as_ref())
        } else {
            vec![single.to_owned()]
        };
        if single.is_empty() {
            self.inner.lock().states.get_mut("google").unwrap().planned = models.clone();
            self.prune(&policy, "google", &models);
        }
        let accounts = catalog
            .as_ref()
            .and_then(|c| c.get("accounts"))
            .and_then(Value::as_array)
            .cloned();
        for m in &models {
            let started = self.now();
            if let Some(acc) = &accounts {
                if !google_account_supports(acc, m) {
                    self.record_failed(
                        &policy,
                        "google",
                        m,
                        started,
                        Value::Null,
                        json!(0),
                        "no_schedulable_credential",
                    );
                    continue;
                }
            }
            self.probe_google_model(&policy, m, &pc, started).await;
        }
    }

    async fn probe_google_model(
        &self,
        policy: &ModelPolicy,
        model: &str,
        pc: &Value,
        started: i64,
    ) {
        let key = canonical_key(policy, "google", model);
        if key.is_empty() {
            return;
        }
        let req = json!({
            "model": model,
            "prompt": if truthy(pc.get("prompt")) { pc["prompt"].clone() } else { json!(DEFAULT_PROMPT) },
            "timeout_ms": if truthy(pc.get("timeout_ms")) { pc["timeout_ms"].clone() } else { n(DEFAULT_TIMEOUT_MS) },
        });
        let vm_of = |r: &Value| -> Value {
            if let Some(v) = r.get("vm_id").filter(|v| truthy(Some(v))) {
                return v.clone();
            }
            if truthy(r.get("account_id")) {
                return json!(format!("gemini:{}", string(r.get("account_id"))));
            }
            Value::Null
        };
        match self.world.run_gemini(&req).await {
            Ok(r) if truthy(r.get("ok")) => {
                let now = self.now();
                let fallback_id = r
                    .get("id")
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(json!("gem_probe"));
                let body = sanitize_cached_message(
                    r.get("body"),
                    &json!({
                        "id": fallback_id,
                        "text": if truthy(r.get("text")) { r["text"].clone() } else { json!("ok") },
                        "model": r.get("model").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(model)),
                        "stop_reason": r.get("stop_reason").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!("end_turn")),
                        "usage": r.get("usage").cloned().unwrap_or(Value::Null),
                    }),
                );
                let vm = {
                    let v = vm_of(&r);
                    if v.is_null() { json!("gemini") } else { v }
                };
                let snap_model = [body.get("model"), r.get("model")]
                    .iter()
                    .copied()
                    .find(|v| truthy(*v))
                    .flatten()
                    .cloned()
                    .unwrap_or(json!(model));
                let text = if truthy(r.get("text")) {
                    string(r.get("text"))
                } else {
                    "ok".into()
                };
                self.inner.lock().states.get_mut("google").unwrap().set(
                    key.clone(),
                    json!({
                        "ok": true,
                        "at": iso_ms(now),
                        "vm_id": vm,
                        "model": snap_model,
                        "canonical_model": key,
                        "text": utf16_prefix(&text, 4000),
                        "status": r.get("status").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(200)),
                        "error": null,
                        "duration_ms": (now - started).max(0),
                        "body": body,
                    }),
                );
            }
            Ok(r) => {
                let e = match r.get("error") {
                    Some(Value::Object(o)) if truthy(o.get("message")) => string(o.get("message")),
                    Some(v) if truthy(Some(v)) => string(Some(v)),
                    _ => "probe_failed".into(),
                };
                let status = r
                    .get("status")
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(json!(0));
                self.record_failed(policy, "google", model, started, vm_of(&r), status, &e);
            }
            Err(e) => {
                self.record_failed(policy, "google", model, started, Value::Null, json!(0), &e)
            }
        }
    }

    pub async fn run_platform_probe(
        &self,
        platform: &str,
        model: &str,
        fallback_default: bool,
    ) -> Value {
        let p = normalize_platform(platform);
        let single = trim(model).to_owned();
        let _flight = if single.is_empty() {
            match self.inflight[p].try_lock() {
                Ok(g) => Some(g),
                Err(_) => {
                    let _w = self.inflight[p].lock().await;
                    return self.snapshot(p, "");
                }
            }
        } else {
            None
        };
        let _serial = self.serial.lock().await;
        {
            let mut g = self.inner.lock();
            let st = g.states.get_mut(p).unwrap();
            st.probing = true;
            if single.is_empty() {
                st.last_run_at = self.now();
            }
        }
        if p == "google" {
            self.probe_google(&single).await;
        } else {
            self.probe_vm_platform(p, &single, fallback_default).await;
        }
        // Node returns the view inside `try` (probing still true), then clears the flag.
        let view = self.snapshot(p, &single);
        self.inner.lock().states.get_mut(p).unwrap().probing = false;
        view
    }
}

fn google_account_supports(accounts: &[Value], model: &str) -> bool {
    if accounts.is_empty() {
        return false;
    }
    let with: Vec<&Value> = accounts
        .iter()
        .filter(|a| {
            a.get("models")
                .and_then(Value::as_array)
                .is_some_and(|m| !m.is_empty())
        })
        .collect();
    if with.is_empty() {
        return true;
    }
    let base = google_base_key(model);
    with.iter().any(|a| {
        a["models"].as_array().unwrap().iter().any(|m| {
            let id = if let Some(s) = m.as_str() {
                s.to_owned()
            } else {
                str_or_empty(m.get("id"))
            };
            google_base_key(&id) == base
        })
    })
}
