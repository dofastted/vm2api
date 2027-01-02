use super::*;

fn present_text(v: Option<&Value>) -> Value {
    if !present(v) {
        return Value::Null;
    }
    let s = trim(&string(v)).to_owned();
    if s.is_empty() { Value::Null } else { json!(s) }
}

fn present_list(v: Option<&Value>) -> Value {
    if let Some(Value::Array(a)) = v {
        let parts: Vec<String> = a
            .iter()
            .filter_map(|x| present_text(Some(x)).as_str().map(str::to_owned))
            .collect();
        return if parts.is_empty() {
            Value::Null
        } else {
            json!(parts.join(", "))
        };
    }
    present_text(v)
}

fn present_int(v: Option<&Value>) -> Value {
    let n = number(v);
    if !n.is_finite() || n < 0.0 {
        Value::Null
    } else {
        num(super::js::round(n))
    }
}

fn first_text(vals: &[Option<&Value>]) -> Value {
    vals.iter()
        .map(|v| present_text(*v))
        .find(|v| !v.is_null())
        .unwrap_or(Value::Null)
}

fn first_list(vals: &[Option<&Value>]) -> Value {
    vals.iter()
        .map(|v| present_list(*v))
        .find(|v| !v.is_null())
        .unwrap_or(Value::Null)
}

fn first_int(vals: &[Option<&Value>]) -> Value {
    vals.iter()
        .map(|v| present_int(*v))
        .find(|v| !v.is_null())
        .unwrap_or(Value::Null)
}

pub fn public_physical_features(vm: &Value) -> Value {
    let obj = |v: Option<&Value>| match v {
        Some(x @ Value::Object(_)) => x.clone(),
        _ => json!({}),
    };
    let fp = obj(vm.get("fingerprint"));
    let mp = obj(vm.get("machine_profile"));
    let mp_hw = obj(mp.get("hardware"));
    let hw = match fp.get("hardware") {
        Some(x @ Value::Object(_)) => x.clone(),
        _ => mp_hw.clone(),
    };
    let machine = obj(vm.get("machine"));
    let runtime = obj(vm.get("runtime"));
    let spec_mib = if truthy(machine.get("memory")) {
        vm2_slot::capacity::memory_mib(&string(machine.get("memory")))
    } else {
        0.0
    };
    let dmi = {
        let nested = obj(hw.get("dmi"));
        let smb = obj(or(&[mp_hw.get("dmi"), machine.get("smbios")]));
        let pick = |k: &str, flat: &str| first_text(&[nested.get(k), hw.get(flat), smb.get(k)]);
        let out = json!({
            "manufacturer": pick("manufacturer", "dmi_manufacturer"),
            "product": pick("product", "dmi_product"),
            "version": pick("version", "dmi_version"),
            "family": pick("family", "dmi_family"),
            "serial": pick("serial", "dmi_serial"),
            "uuid": pick("uuid", "dmi_uuid"),
        });
        if out
            .as_object()
            .is_some_and(|m| m.values().any(|v| truthy(Some(v))))
        {
            out
        } else {
            Value::Null
        }
    };
    let mem = {
        let a = present_int(hw.get("memory_bytes"));
        let b = present_int(mp_hw.get("memory_bytes"));
        if !a.is_null() {
            a
        } else if !b.is_null() {
            b
        } else if spec_mib > 0.0 {
            num(spec_mib * 1024.0 * 1024.0)
        } else {
            Value::Null
        }
    };
    let mut o = Obj::new();
    o.set(
        "observed_at",
        first_text(&[
            hw.get("observed_at"),
            mp_hw.get("observed_at"),
            fp.get("collected_at"),
            runtime.get("identity_collected_at"),
        ]),
    )
    .set(
        "runtime_type",
        or(&[vm.get("runtime_type")])
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| json!(super::summary::runtime_kind(vm))),
    )
    .set(
        "hostname",
        first_text(&[
            fp.get("display_hostname"),
            fp.get("hostname"),
            mp.get("display_hostname"),
            mp.get("hostname"),
        ]),
    )
    .set("os_id", first_text(&[fp.get("os_id"), mp.get("os_id")]))
    .set(
        "os_pretty",
        first_text(&[fp.get("os_pretty"), mp.get("os_pretty")]),
    )
    .set(
        "kernel_release",
        first_text(&[
            fp.get("guest_kernel_release"),
            fp.get("kernel_release"),
            mp.get("kernel_release"),
        ]),
    )
    .set(
        "arch",
        first_text(&[
            fp.get("stainless_arch"),
            fp.get("arch"),
            mp.get("stainless_arch"),
            mp.get("arch"),
        ]),
    )
    .set(
        "machine_id_present",
        !first_text(&[
            fp.get("guest_machine_id"),
            fp.get("machine_id"),
            hw.get("machine_id"),
            mp.get("device_id"),
            mp.get("machine_id"),
        ])
        .is_null(),
    )
    .set(
        "timezone",
        first_text(&[fp.get("timezone"), mp.get("timezone"), vm.get("timezone")]),
    )
    .set(
        "locale",
        first_text(&[fp.get("locale"), mp.get("locale"), vm.get("locale")]),
    )
    .set(
        "cpu_model",
        first_text(&[
            hw.get("cpu_model"),
            mp_hw.get("cpu_model"),
            machine.get("cpu_model"),
        ]),
    )
    .set(
        "cpu_cores",
        first_int(&[
            hw.get("cpu_cores"),
            mp_hw.get("cpu_cores"),
            machine.get("vcpus"),
        ]),
    )
    .set("memory_bytes", mem)
    .set(
        "root_disk",
        first_text(&[
            hw.get("root_disk"),
            mp_hw.get("root_disk"),
            machine.get("disk_serial"),
        ]),
    )
    .set(
        "mac",
        first_text(&[hw.get("mac"), mp_hw.get("mac"), machine.get("mac")]),
    )
    .set("dmi", dmi)
    .set(
        "shell",
        first_list(&[hw.get("shell"), fp.get("shell"), mp.get("shell")]),
    )
    .set(
        "package_managers",
        first_list(&[
            hw.get("package_managers"),
            fp.get("package_managers"),
            mp.get("package_managers"),
        ]),
    )
    .set(
        "runtimes",
        first_list(&[hw.get("runtimes"), fp.get("runtimes"), mp.get("runtimes")]),
    );
    if truthy(mp.get("os_family")) {
        o.set("os_family", present_text(mp.get("os_family")))
            .set("stainless_os", present_text(mp.get("stainless_os")))
            .set("os_version", present_text(mp.get("os_version")))
            .set("machine_home", present_text(mp.get("machine_home")));
    }
    o.build()
}
