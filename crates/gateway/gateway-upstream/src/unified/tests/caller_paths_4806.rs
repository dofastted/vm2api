//! vm2api#4806 re-review: caller working directory facts through the real inbound chain
//! (`AnthropicWireParser` → `AnthropicPreSanitizer` → `CcNativeBuilder`).

use gateway_ir::{AttemptDraft, SlotContext, TargetChannel};
use gateway_platform::cc_native::{CcNativeBuildOptions, CcNativeBuilder, CcPromptSectionsConfig};
use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};
use gateway_sanitize::{PlatformPreSanitizer, anthropic::AnthropicPreSanitizer};
use serde_json::{Value, json};
use std::sync::Arc;

const CLIENT_CWD: &str = "/home/localuser/demo-project";
const SLOT_ROOT: &str = "/home/slotuser/work";

struct Out {
    envelope: Value,
    draft: AttemptDraft,
    payload_messages: Value,
}

fn run(system: &[&str], verbatim: bool, slot_os: &str, mode: &str, env_section: bool) -> Out {
    run_with_user(system, "inspect repo", verbatim, slot_os, mode, env_section)
}

fn run_with_user(
    system: &[&str],
    user: &str,
    verbatim: bool,
    slot_os: &str,
    mode: &str,
    env_section: bool,
) -> Out {
    let blocks: Vec<Value> = system
        .iter()
        .map(|t| json!({"type": "text", "text": t}))
        .collect();
    let raw = json!({
        "model": "claude-sonnet-5-5", "stream": true, "max_tokens": 128,
        "system": blocks,
        "messages": [{"role": "user", "content": user}],
    })
    .to_string();
    let req = AnthropicWireParser
        .parse_normalized(raw.as_bytes(), &Default::default())
        .unwrap();
    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-4806");
    ctx.crag_caller_paths_verbatim = verbatim;
    ctx.effective_work_root = Some(SLOT_ROOT.into());
    ctx.slot_os_family = Some(slot_os.into());
    ctx.persona_preset = Some(mode.into());
    AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();
    let opts = CcNativeBuildOptions {
        prompt_sections: (!env_section).then(|| CcPromptSectionsConfig {
            core_prompt: true,
            behavior_guidance: true,
            ..Default::default()
        }),
        ..Default::default()
    };
    let out = CcNativeBuilder
        .fill_with_options(&draft, &ctx, &opts)
        .unwrap();
    Out {
        payload_messages: serde_json::to_value(&out.payload.messages).unwrap(),
        envelope: out.transport_envelope.unwrap(),
        draft,
    }
}

fn caller_cwd(out: &Out) -> Option<&str> {
    out.envelope.get("caller_cwd").and_then(Value::as_str)
}

/// Bare `cwd:` inside the caller's `# Environment` (or `<env>`) is the working directory, the same
/// as the `Primary working directory:` label, on every gate/OS combination; outside an environment
/// section it is ordinary prose and never becomes a cwd.
pub(super) fn bare_cwd_key_in_environment_is_the_caller_working_directory() {
    let env = |key: &str, eol: &str| {
        format!(
            "# Environment{eol} - {key}: {CLIENT_CWD}{eol} - Platform: darwin{eol} - Shell: zsh"
        )
    };
    for (verbatim, slot_os) in [
        (true, "linux"),
        (true, "darwin"),
        (false, "linux"),
        (false, "darwin"),
    ] {
        for mode in ["official_full", "zero"] {
            let reference = run(
                &[&env("Primary working directory", "\n")],
                verbatim,
                slot_os,
                mode,
                true,
            );
            let label = format!("verbatim={verbatim} slot={slot_os} mode={mode}");
            for text in [
                env("cwd", "\n"),
                env("cwd", "\r\n"),
                env("CWD", "\n"),
                format!("<env>\ncwd: {CLIENT_CWD}\nPlatform: darwin\nShell: zsh\n</env>"),
            ] {
                let out = run(&[&text], verbatim, slot_os, mode, true);
                assert!(caller_cwd(&out).is_some(), "{label} {text:?}");
                assert_eq!(caller_cwd(&out), caller_cwd(&reference), "{label} {text:?}");
                assert_eq!(
                    out.draft.outbound_caller_cwd, reference.draft.outbound_caller_cwd,
                    "{label} {text:?}"
                );
                // Whatever went out maps back to exactly what the client sent.
                let sent = caller_cwd(&out).unwrap();
                assert_eq!(
                    out.draft.id_map.restore_virtual_paths_in_json(
                        &json!({"command": format!("cd {sent}")}).to_string()
                    ),
                    json!({"command": format!("cd {CLIENT_CWD}")}).to_string(),
                    "{label} {text:?}"
                );
            }
            if verbatim {
                assert_eq!(caller_cwd(&reference), Some(CLIENT_CWD), "{label}");
            }
            for prose in [
                format!("Deploy notes\ncwd: {CLIENT_CWD}\nrun make"),
                format!("# Project\n - cwd: {CLIENT_CWD}\n - Platform: darwin\n - Shell: zsh"),
            ] {
                let out = run(&[&prose], verbatim, slot_os, mode, true);
                assert_eq!(caller_cwd(&out), None, "{label} {prose:?}");
            }
        }
    }
}

/// P2-1 wire contract with CRAG (crag#137 renders it): whatever prompt mode, the caller's cwd
/// travels as the top-level `caller_cwd` and, for `caller_paths_verbatim_v1` workers, its memory
/// dir as `crag_prompt_spec.sections.environment.memory_dir`, both verbatim. Absent facts stay
/// absent: nothing is derived from the slot and no `# Environment` is synthesized.
pub(super) fn caller_path_facts_reach_crag_in_every_prompt_mode_and_are_never_synthesized() {
    let mem = "/home/localuser/.claude/projects/-client-different-project/memory";
    let memory = format!("# Memory\nYou have a persistent file-based memory at `{mem}/`.");
    let env =
        format!("# Environment\n - Primary working directory: {CLIENT_CWD}\n - Platform: linux");
    for verbatim in [true, false] {
        for (mode, env_section) in [
            ("official_full", true),
            ("official_full", false),
            ("zero", true),
        ] {
            for has_cwd in [true, false] {
                let label =
                    format!("verbatim={verbatim} mode={mode} env={env_section} cwd={has_cwd}");
                let system: Vec<&str> = if has_cwd {
                    vec![&memory, &env]
                } else {
                    vec![&memory]
                };
                let out = run(&system, verbatim, "darwin", mode, env_section);
                let spec_env = &out.envelope["crag_prompt_spec"]["sections"]["environment"];
                if has_cwd && verbatim {
                    assert_eq!(caller_cwd(&out), Some(CLIENT_CWD), "{label}");
                } else if has_cwd {
                    let sent = caller_cwd(&out).expect(&label);
                    assert_eq!(
                        out.draft
                            .id_map
                            .restore_virtual_paths_in_json(&json!({"p": sent}).to_string()),
                        json!({"p": CLIENT_CWD}).to_string(),
                        "{label}"
                    );
                } else {
                    assert_eq!(caller_cwd(&out), None, "{label}");
                    assert!(spec_env.get("cwd").is_none(), "{label}");
                }
                assert_eq!(
                    spec_env.get("memory_dir").and_then(Value::as_str),
                    verbatim.then_some(mem),
                    "{label}"
                );
                let wire = out.envelope.to_string();
                assert!(
                    !wire.contains("# Environment"),
                    "{label}: no synthesized env section"
                );
                if !has_cwd {
                    assert!(!wire.contains(SLOT_ROOT), "{label}: no slot-derived cwd");
                }
            }
        }
    }
}

/// r3 review: a bare `cwd:` inside a Markdown code fence or an unclosed `<env>` is the user's own
/// example, never the working directory. On an old kernel (cross-OS mapping on) the text must
/// also reach CRAG byte for byte, from `system` and from the first user message alike.
pub(super) fn bare_cwd_in_code_fences_or_unclosed_env_is_not_a_working_directory() {
    let p = "/Users/example/repo";
    for text in [
        format!("Explain this config:\n```yaml\n# Environment\ncwd: {p}\nrun: make\n```"),
        format!("Explain this config:\n~~~yaml\n# Environment\ncwd: {p}\nrun: make\n~~~"),
        format!("# Environment\n - Platform: linux\n```yaml\ncwd: {p}\n```"),
        format!("Notes\n<env>\ncwd: {p}\nrun: make"),
        format!("Intro\n<env>\n# Project\n - cwd: {p}"),
    ] {
        for (verbatim, slot_os) in [(false, "linux"), (false, "darwin"), (true, "linux")] {
            let label = format!("verbatim={verbatim} slot={slot_os} {text:?}");
            let from_user = run_with_user(&[], &text, verbatim, slot_os, "official_full", true);
            assert_eq!(caller_cwd(&from_user), None, "user {label}");
            assert_eq!(from_user.draft.outbound_caller_cwd, None, "user {label}");
            let wire = from_user.envelope.to_string();
            assert!(!wire.contains(SLOT_ROOT), "user {label}");
            let quoted = serde_json::to_string(&text).unwrap();
            let messages = serde_json::to_string(&from_user.payload_messages).unwrap();
            assert!(
                messages.contains(&quoted[1..quoted.len() - 1]),
                "user text not verbatim: {label}: {messages}"
            );
            let from_system = run(&[&text], verbatim, slot_os, "official_full", true);
            assert_eq!(caller_cwd(&from_system), None, "system {label}");
            assert_eq!(
                from_system.draft.outbound_caller_cwd, None,
                "system {label}"
            );
            assert_eq!(
                from_system
                    .draft
                    .id_map
                    .restore_virtual_paths_in_json(&json!({"p": p}).to_string()),
                json!({"p": p}).to_string(),
                "system {label}: no path mapping recorded"
            );
        }
    }
}
