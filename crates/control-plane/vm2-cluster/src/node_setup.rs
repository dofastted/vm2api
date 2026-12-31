//! Merges Claude onboarding flags inside node Docker slots (baked kernels skip host-side setup, and CRAG 502s without them).

use std::collections::HashMap;

use parking_lot::Mutex;
use vm2_slot::env::SlotEnv;
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::kind::{ModeOpts, is_codex_vm, is_kvm_runtime, slot_home};
use vm2_slot::owner::official_cc_uid_gid;
use vm2_slot::slot_exec::{SlotExecOpts, slot_exec_argv, slot_exec_cmd};

pub const NODE_CLAUDE_SETUP_PY: &str = concat!(
    "\n",
    "import json, os\n",
    "home = os.environ.get(\"HOME\") or \"/home/kincli\"\n",
    "want = (\"/run/kin/work\", home)\n",
    "for f in (home + \"/.claude/.claude.json\", home + \"/.claude.json\"):\n",
    "    changed = False\n",
    "    try:\n",
    "        doc = json.load(open(f))\n",
    "    except FileNotFoundError:\n",
    "        os.makedirs(os.path.dirname(f), mode=0o700, exist_ok=True)\n",
    "        doc = {}\n",
    "        changed = True\n",
    "    if not isinstance(doc, dict):\n",
    "        continue\n",
    "    if doc.get(\"hasCompletedOnboarding\") is not True:\n",
    "        doc[\"hasCompletedOnboarding\"] = True\n",
    "        changed = True\n",
    "    if not isinstance(doc.get(\"theme\"), str) or not doc[\"theme\"]:\n",
    "        doc[\"theme\"] = \"dark\"\n",
    "        changed = True\n",
    "    if not isinstance(doc.get(\"projects\"), dict):\n",
    "        doc[\"projects\"] = {}\n",
    "        changed = True\n",
    "    for folder in want:\n",
    "        p = doc[\"projects\"].get(folder)\n",
    "        p = p if isinstance(p, dict) else {}\n",
    "        if p.get(\"hasTrustDialogAccepted\") is not True:\n",
    "            p[\"hasTrustDialogAccepted\"] = True\n",
    "            doc[\"projects\"][folder] = p\n",
    "            changed = True\n",
    "    if not changed:\n",
    "        continue\n",
    "    existed = os.path.exists(f)\n",
    "    mode = os.stat(f).st_mode & 0o777 if existed else 0o600\n",
    "    tmp = f + \".kin-setup.tmp\"\n",
    "    with open(tmp, \"w\") as fh:\n",
    "        fh.write(json.dumps(doc) + \"\\n\")\n",
    "    os.chmod(tmp, mode)\n",
    "    os.replace(tmp, f)\n",
    "    print(\"patched\", f)\n",
);

pub const NODE_SETUP_RECHECK_MS: i64 = 10 * 60_000;
pub const NODE_SETUP_INTERVAL_MS: i64 = 60_000;
fn str_field(v: Option<&JsValue>) -> Option<&str> {
    v.and_then(JsValue::as_str).filter(|s| !s.is_empty())
}

pub fn vm_node_id(vm: &JsValue) -> Option<&str> {
    str_field(vm.get("node_id"))
}

pub fn baked_kernel(vm: &JsValue) -> bool {
    vm_node_id(vm).is_some()
}

pub fn node_exec_user(vm: &JsValue, env: &SlotEnv) -> String {
    if let Some(u) = str_field(vm.get("runtime").and_then(|r| r.get("user"))) {
        return u.to_string();
    }
    let id = vm.get("id").and_then(JsValue::as_str).unwrap_or("");
    let o = official_cc_uid_gid(id, env);
    format!(
        "{}:{}",
        vm2_slot::jscompat_local::json::js_number_to_string(o.uid),
        vm2_slot::jscompat_local::json::js_number_to_string(o.gid)
    )
}

fn setup_argv() -> Vec<String> {
    vec!["python3".into(), "-c".into(), NODE_CLAUDE_SETUP_PY.into()]
}

pub fn guard_setup_cmd(vm: &JsValue, env: &SlotEnv) -> Option<(Vec<String>, String)> {
    if !baked_kernel(vm) || is_kvm_runtime(vm) {
        return None;
    }
    let opts = SlotExecOpts {
        detach: true,
        user: Some(node_exec_user(vm, env)),
        ..SlotExecOpts::default()
    };
    Some(slot_exec_cmd(vm, &setup_argv(), &opts))
}

pub fn supervisor_setup_argv(
    vm: &JsValue,
    headless_bridge: bool,
    env: &SlotEnv,
) -> Option<Vec<String>> {
    if headless_bridge || !baked_kernel(vm) || is_codex_vm(vm) || is_kvm_runtime(vm) {
        return None;
    }
    let home = slot_home(vm, &ModeOpts::default(), env);
    let opts = SlotExecOpts {
        user: Some(node_exec_user(vm, env)),
        env: vec![format!("HOME={home}")],
        ..SlotExecOpts::default()
    };
    Some(slot_exec_argv(vm, &setup_argv(), &opts))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupOutcome {
    None,
    Patched,
    Failed,
}

impl SetupOutcome {
    pub fn action(&self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Patched => Some("node_claude_setup"),
            Self::Failed => Some("node_claude_setup_failed"),
        }
    }
}

#[derive(Default)]
pub struct SetupMemo {
    at: Mutex<HashMap<String, i64>>,
}

impl SetupMemo {
    pub fn due(&self, vm_id: &str, now_ms: i64) -> bool {
        let last = self.at.lock().get(vm_id).copied().unwrap_or(0);
        now_ms - last >= NODE_SETUP_RECHECK_MS
    }

    pub fn record(&self, vm_id: &str, now_ms: i64, ok: bool, stdout: &str) -> SetupOutcome {
        if !ok {
            return SetupOutcome::Failed;
        }
        self.at.lock().insert(vm_id.to_string(), now_ms);
        if stdout.contains("patched") {
            SetupOutcome::Patched
        } else {
            SetupOutcome::None
        }
    }
}
