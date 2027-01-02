use super::*;

struct NoPackageEnv {
    env: SlotEnv,
    routing: JsValue,
}

impl NodeBootEnv for NoPackageEnv {
    fn env(&self) -> &SlotEnv {
        &self.env
    }
    fn project_root(&self) -> PathBuf {
        PathBuf::new()
    }
    fn routing(&self) -> JsValue {
        self.routing.clone()
    }
    fn write_worker_files(&self, _: &JsValue, _: bool) -> Result<(), String> {
        Ok(())
    }
    fn live_wrap_files(&self, _: bool) -> Result<Option<Vec<BinFile>>, (String, String)> {
        Ok(None)
    }
    fn crag_payload(&self, _: bool) -> ClusterResult<Option<(Vec<BinFile>, String)>> {
        Ok(None)
    }
    fn slot_binaries(&self) -> Vec<(String, Option<Vec<u8>>)> {
        Vec::new()
    }
    fn now_ms(&self) -> i64 {
        0
    }
}

#[test]
fn auth_push_protects_active_crag_slots_and_names_the_missing_arch() {
    let wrap = json!({ "inference": { "dataplane": "wrap" } });
    let crag = json!({ "inference": { "dataplane": "crag" } });
    let unset = json!({});
    let missing = |arch| AuthCragPush::PackageMissing { arch };
    for (vm, routing, want) in [
        (
            json!({ "dataplane": "official-cc" }),
            &wrap,
            AuthCragPush::ActiveCrag,
        ),
        (json!({}), &crag, AuthCragPush::ActiveCrag),
        (
            json!({ "kernel_installation": { "kernel": "crag" } }),
            &unset,
            AuthCragPush::ActiveCrag,
        ),
        (
            json!({ "dataplane": "wrap", "kernel_installation": { "kernel": "crag" } }),
            &crag,
            missing("amd64"),
        ),
        (
            json!({ "dataplane": "cli-node", "runtime": { "runtime_variant": "crag-v2" } }),
            &wrap,
            missing("amd64"),
        ),
        (
            json!({ "kernel_installation": { "kernel": "crag" } }),
            &wrap,
            missing("amd64"),
        ),
        (json!({ "dataplane": "wrap" }), &crag, missing("amd64")),
        (
            json!({ "runtime": { "arch": "arm64" } }),
            &wrap,
            missing("arm64"),
        ),
    ] {
        let mut vm = vm;
        vm["id"] = json!("vm-1");
        vm["node_id"] = json!("node-1");
        let env = NoPackageEnv {
            env: SlotEnv::empty(),
            routing: to_js(routing),
        };
        let got = auth_crag_payload(&env, &to_js(&vm)).unwrap();
        assert_eq!(got.err(), Some(want), "{vm}");
    }
}

fn elf(machine: u8) -> Vec<u8> {
    let mut bytes = vec![0; 64];
    bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
    bytes[18] = machine;
    bytes
}

#[test]
fn only_amd64_programs_are_pushed_to_a_node() {
    let one = |data| [("kin-egress".to_owned(), data)];
    assert!(require_amd64_binaries(&one(Some(elf(62)))).is_ok());
    assert!(require_amd64_binaries(&one(None)).is_ok());
    for bad in [elf(183), b"#!/bin/sh\n".to_vec(), Vec::new()] {
        let error = require_amd64_binaries(&one(Some(bad))).unwrap_err();
        assert_eq!(error.code, "slot_payload_invalid");
    }
}
