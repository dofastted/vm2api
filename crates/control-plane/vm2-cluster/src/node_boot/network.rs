use super::*;

pub async fn probe_remote_accel(s: &dyn SshSession, allow_tcg: bool) -> Result<String, String> {
    match run_remote(
        s,
        "test -c /dev/kvm && test -r /dev/kvm && test -w /dev/kvm",
        Some(Duration::from_millis(8_000)),
        None,
    )
    .await
    {
        Ok(_) => Ok("kvm".into()),
        Err(_) if allow_tcg => Ok("tcg".into()),
        Err(_) => Err("节点没有 /dev/kvm，且未允许 TCG".into()),
    }
}

pub async fn ensure_remote_network(
    bs: &BootSession<'_>,
    name: &str,
    bridge: &str,
    masquerade: bool,
    labels: Value,
    prefix: Option<u32>,
    pool_config: Option<&vm2_slot::jscompat_local::json::JsObject>,
) -> ClusterResult<(String, String, String, String)> {
    let mut info = bs
        .docker()
        .inspect_network(name)
        .await
        .map_err(eng)?
        .map(|v| to_serde(&v));
    if info.is_none() {
        // No conflict data means no safe explicit choice: let the daemon pool decide.
        let ipam = match bs.docker().list_networks().await {
            Ok(nets) => {
                let nets: Vec<Value> = nets.iter().map(to_serde).collect();
                let routes = run_remote(bs.s(), "ip route", None, None)
                    .await
                    .unwrap_or_default();
                Some(
                    remote_egress_ipam(name, &nets, &routes, pool_config, prefix)
                        .map_err(|c| ClusterError::new(502, &c, c.clone()))?,
                )
            }
            Err(_) => None,
        };
        let body = network_create_body(name, bridge, masquerade, &labels, ipam.as_ref());
        bs.docker()
            .create_network(&to_js(&body))
            .await
            .map_err(eng)?;
        info = bs
            .docker()
            .inspect_network(name)
            .await
            .map_err(eng)?
            .map(|v| to_serde(&v));
    }
    let Some((subnet, gateway)) = info.as_ref().and_then(ipv4_config_of) else {
        return Err(ClusterError::new(
            502,
            "egress_network_failed",
            format!("egress network {name} has no subnet"),
        ));
    };
    Ok((name.into(), subnet, gateway, bridge.into()))
}

pub async fn resolve_remote_egress_ports(
    s: &dyn SshSession,
    root: &str,
    vm_id: &str,
    dir: &str,
) -> ClusterResult<(u32, u32)> {
    if let Ok(Some(body)) = read_remote_file_no_follow(s, &format!("{dir}/egress.json"), None).await
    {
        if let Ok(cfg) = serde_json::from_slice::<Value>(&body) {
            let p = |k: &str| {
                vm2_slot::egress::helper::port_from_listen_spec(
                    cfg.get(k).map(crate::js::to_js).as_ref(),
                )
            };
            let (t, d) = (p("listen_tcp"), p("listen_dns"));
            if t > 0 && d > 0 {
                return Ok((t, d));
            }
        }
    }
    let out = run_remote(s, &allocated_ports_script(root), None, None)
        .await
        .unwrap_or_default();
    let used: std::collections::BTreeSet<u32> = out
        .split('\n')
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .filter(|p| *p > 0 && *p < 65536)
        .collect();
    let pair = if used.is_empty() {
        vm2_slot::naming::ports_for_proxy(vm_id)
    } else {
        vm2_slot::naming::ports_for_proxy_probing(
            vm_id,
            |p| used.contains(&p.tcp) || used.contains(&p.dns),
            u32::MAX,
        )
        .ok_or_else(|| {
            ClusterError::new(
                502,
                "egress_ports_exhausted",
                "egress_ports_exhausted: no free pair in 8000 slots from 20000",
            )
        })?
    };
    Ok((pair.tcp, pair.dns))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Egress {
    pub mode: String,
    pub network: String,
    pub egress: Option<String>,
    pub ip: String,
}

pub(super) async fn boot_ipv6(env: &dyn NodeBootEnv, vm: &JsValue) -> bool {
    vm2_slot::socks::proxy_blocked_reason(vm.get("proxy"), false).is_some()
        && env.ipv6_enabled().await
}

/// Shared egress mode is unsupported on nodes; refuse instead of falling back.
pub async fn ensure_remote_egress(
    bs: &BootSession<'_>,
    env: &dyn NodeBootEnv,
    vm: &JsValue,
    image_ref: &str,
    binary_digest: &str,
    ipv6: bool,
) -> Result<Egress, BootResult> {
    let proxy = vm.get("proxy");
    if let Some(b) = vm2_slot::socks::proxy_blocked_reason(proxy, ipv6) {
        return Err(BootResult::fail(b, b));
    }
    if vm2_slot::naming::is_shared_mode_vm(vm) && !is_local_egress_proxy(proxy) {
        return Err(BootResult::fail(
            "shared_egress_unsupported",
            "节点共享出口暂不支持（S10-15）",
        ));
    }
    let pool = env.pool_config();
    let net_err = |e: ClusterError| BootResult::from_err(&e);
    if is_local_egress_proxy(proxy) {
        let id = proxy
            .and_then(|p| p.get("id"))
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string)
            .unwrap_or_else(|| LOCAL_EGRESS_ID.to_string());
        let (name, ..) = ensure_remote_network(
            bs,
            &network_name(&id),
            &bridge_name(&id),
            true,
            json!({}),
            None,
            pool.as_ref(),
        )
        .await
        .map_err(net_err)?;
        return Ok(Egress {
            mode: "local".into(),
            network: name,
            egress: None,
            ip: String::new(),
        });
    }
    let proxy_id = proxy
        .and_then(|p| p.get("id"))
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string);
    let proxy_url = vm2_slot::socks::bound_proxy_url(proxy, ipv6).unwrap_or_default();
    let (Some(proxy_id), false) = (proxy_id, proxy_url.is_empty()) else {
        return Err(BootResult::fail(
            "proxy_required",
            "bound SOCKS5 id and url required; refusing fallback",
        ));
    };
    if bs.host().uid != 0 && !bs.host().sudo {
        return Err(BootResult::fail(
            "egress_sudo_required",
            "节点需要 root 或免密 sudo 才能为 SOCKS5 出口写 iptables",
        ));
    }
    let id = js_s(vm, "id");
    let names = slot_egress_names(&id);
    let slot_dir = crate::manager::remote_slot_dir(bs.host(), &id);
    let dir = format!("{slot_dir}/egress");
    let (tcp, dns) = resolve_remote_egress_ports(bs.s(), &bs.host().root, &id, &dir)
        .await
        .map_err(net_err)?;
    let slot_bin = shell_quote(&format!("{slot_dir}/slot-bin"));
    run_remote(
        bs.s(),
        &format!("umask 077 && mkdir -p {slot_bin} && chmod 755 {slot_bin}"),
        None,
        None,
    )
    .await
    .map_err(net_err)?;
    let (net_name, subnet, gateway, bridge) = ensure_remote_network(
        bs,
        &names.network,
        &names.bridge,
        false,
        json!({"kin.egress.vm": id}),
        None,
        pool.as_ref(),
    )
    .await
    .map_err(net_err)?;
    let empty_types = vm2_slot::egress::config::proxy_dns_empty_types(proxy);
    let dns_upstream = vm2_slot::egress::ops::configured_dns_upstream(pool.as_ref());
    let cfg =
        vm2_slot::egress::config::egress_config_for(&vm2_slot::egress::config::EgressConfigInput {
            proxy_id: &proxy_id,
            proxy_url: &proxy_url,
            listen_tcp: &format!("{gateway}:{tcp}"),
            listen_dns: &format!("{gateway}:{dns}"),
            dns_upstream: Some(&dns_upstream),
            dns_empty_types: empty_types,
            domain_forward: proxy.and_then(|p| p.get("domain_forward"))
                == Some(&JsValue::Bool(true)),
            routes: Vec::new(),
            pool_config: pool.as_ref(),
            proxy,
            internal_probe_env: false,
        });
    let body = vm2_slot::egress::config::egress_config_body(&cfg);
    let (digest, spec) = remote_egress_container(
        &id,
        &proxy_id,
        &dir,
        image_ref,
        &body,
        bs.host().uid,
        bs.host().gid,
        binary_digest,
    );
    let existing = bs
        .docker()
        .inspect_container(&names.egress)
        .await
        .map_err(|e| net_err(eng(e)))?
        .map(|v| to_serde(&v));
    let cfg_file = format!("{dir}/egress.json");
    let mut reuse = can_reuse_remote_egress(existing.as_ref(), &digest)
        && can_reload_remote_egress(existing.as_ref());
    let rng = bs.rng;
    if reuse {
        match read_remote_file_no_follow(bs.s(), &cfg_file, None)
            .await
            .ok()
            .flatten()
        {
            None => reuse = false,
            Some(cur) if cur != body.as_bytes() => {
                let sftp = crate::gate::open_sftp(bs.s()).await.map_err(net_err)?;
                write_remote_file(&*sftp, rng, &cfg_file, body.as_bytes(), 0o600, None, None)
                    .await
                    .map_err(net_err)?;
                bs.docker()
                    .kill(&names.egress, "HUP")
                    .await
                    .map_err(|e| net_err(eng(e)))?;
            }
            Some(_) => {}
        }
    }
    if !reuse {
        run_remote(
            bs.s(),
            &format!(
                "umask 077 && mkdir -p {} && chmod 700 {}",
                shell_quote(&dir),
                shell_quote(&dir)
            ),
            None,
            None,
        )
        .await
        .map_err(net_err)?;
        let sftp = crate::gate::open_sftp(bs.s()).await.map_err(net_err)?;
        write_remote_file(&*sftp, rng, &cfg_file, body.as_bytes(), 0o600, None, None)
            .await
            .map_err(net_err)?;
        if existing.is_some() {
            bs.docker()
                .remove_container(&names.egress, true, true)
                .await
                .map_err(|e| net_err(eng(e)))?;
        }
        bs.docker()
            .create_container(&names.egress, &to_js(&spec))
            .await
            .map_err(|e| net_err(eng(e)))?;
        bs.docker()
            .container_action(&names.egress, "start", None)
            .await
            .map_err(|e| net_err(eng(e)))?;
    }
    run_remote(
        bs.s(),
        &format!(
            "bash -c {}",
            shell_quote(&egress_listen_probe(&gateway, tcp))
        ),
        Some(Duration::from_millis(20_000)),
        Some("egress_not_listening"),
    )
    .await
    .map_err(net_err)?;
    let plan = vm2_slot::egress::iptables::iptables_plan(&vm2_slot::egress::iptables::PlanInput {
        chain: &names.chain,
        bridge: &bridge,
        subnet: &subnet,
        tcp_port: tcp,
        dns_port: dns,
    });
    run_remote(
        bs.s(),
        &remote_iptables_script(&plan.add, bs.host().uid != 0),
        None,
        Some("egress_iptables_failed"),
    )
    .await
    .map_err(net_err)?;
    Ok(Egress {
        mode: "socks".into(),
        network: net_name,
        egress: Some(names.egress),
        ip: String::new(),
    })
}
