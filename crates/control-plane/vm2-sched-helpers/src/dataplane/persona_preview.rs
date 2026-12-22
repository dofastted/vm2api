//! crs-persona.mjs:1006 `personaPreviewVars({ timezone, model })` and the official-prompt helpers
//! it reaches (official-profiles.mjs `officialPromptShape`, `officialModelLine`,
//! `renderOfficial303Guidance`, `buildOfficial303Environment`; official-cc-system-2.1.241.mjs
//! `buildOverwriteEnvironmentSection` with the preview's facts only), lifted byte for byte out of
//! vm2-dataplane `kernel::persona_hide` so the panel's `GET /api/panel/persona/preview-vars` does
//! not need vm2-dataplane. The prompt texts are the same two embedded assets
//! (`assets/persona-texts.json.gz`, `assets/persona-preview-texts.json.gz`).

use serde_json::{Map, Value, json};
use std::io::Read;
use std::sync::LazyLock;
use vm2_core::jscompat_local::string::{js_trim as trim, utf16_len as len16};
use vm2_core::jscompat_local::value::{to_js_string, truthy};
use vm2_jscompat::regexp::Regex as JsRe;
use vm2_jscompat::string::{lossy, w};

type Lazy = LazyLock<JsRe>;

/// A static ECMAScript regex copied from Node; a parse failure is a build-time bug.
fn re(p: &str, f: &str) -> JsRe {
    match JsRe::new(p, f) {
        Ok(r) => r,
        Err(e) => unreachable!("static JS regex {p}: {e:?}"),
    }
}

// ----------------------------------------------------------------------------- texts

static TEXTS_GZ: &[u8] = include_bytes!("../../assets/persona-texts.json.gz");

/// The official prompt constants the preview reads (tests/golden/gen/extract-persona-texts.mjs).
struct Texts {
    official_cli_version: String,
    cli_system: String,
    compact_identity: String,
    agent_prompt_303: String,
    agent_expansion: String,
    continuation: String,
    reporting: String,
    harness: String,
    guidance: String,
    env_intro: String,
    env_untrusted: String,
    env_instructions: Option<String>,
    guidance_base: String,
    deltas: Map<String, Value>,
}

static T: LazyLock<Texts> = LazyLock::new(|| {
    let mut raw = String::new();
    let _ = flate2::read::GzDecoder::new(TEXTS_GZ).read_to_string(&mut raw);
    let v: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    Texts {
        official_cli_version: s("official_cli_version"),
        cli_system: s("crs_official_cli_system"),
        compact_identity: s("crs_compact_identity"),
        agent_prompt_303: s("crs_official_agent_prompt_303"),
        agent_expansion: s("crs_agent_expansion"),
        continuation: s("crs_official_continuation"),
        reporting: s("crs_reporting_outcomes"),
        harness: s("official_303_harness"),
        guidance: s("official_303_guidance"),
        env_intro: s("official_303_env_intro"),
        env_untrusted: s("official_303_env_untrusted"),
        env_instructions: v
            .get("official_303_env_instructions")
            .and_then(Value::as_str)
            .map(str::to_owned),
        guidance_base: s("guidance_base"),
        deltas: v
            .get("model_guidance_deltas")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
    }
});

const DYNAMIC_BOUNDARY: &str = "__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__";
const INTERACTIVE_GUIDANCE_BULLET: &str = " - If you need the user to run a shell command themselves (e.g., an interactive login like `gcloud auth login`), suggest they type `! <command>` in the prompt \u{2014} the `!` prefix runs the command in this session so its output lands directly in the conversation.\n";
const CONFIRM_ANCHOR: &str = "use a generic client name or ask the user.";

/// official-profiles.mjs `MODEL_SENTENCE_CATALOG`.
const MODEL_SENTENCE_CATALOG: &[(&str, &str, &str)] = &[
    ("claude-3-5-haiku", "Haiku 3.5", "February 2025"),
    ("claude-haiku-4", "Haiku 4.5", "February 2025"),
    ("claude-haiku-4-5", "Haiku 4.5", "February 2025"),
    ("claude-haiku-5-5", "Haiku 5.5", "June 2026"),
    ("claude-3-5-sonnet", "Sonnet 3.5", "January 2025"),
    ("claude-3-7-sonnet", "Sonnet 3.7", "January 2025"),
    ("claude-sonnet-4", "Sonnet 4", "January 2025"),
    ("claude-sonnet-4-5", "Sonnet 4.5", "January 2025"),
    ("claude-sonnet-4-6", "Sonnet 4.6", "August 2025"),
    ("claude-sonnet-5", "Sonnet 5", "January 2026"),
    ("claude-sonnet-5-5", "Sonnet 5.5", "June 2026"),
    ("claude-sonnet-5-6", "Sonnet 5.6", "October 2026"),
    ("claude-opus-4-0", "Opus 4", "January 2025"),
    ("claude-opus-4-1", "Opus 4.1", "January 2025"),
    ("claude-opus-4-5", "Opus 4.5", "May 2025"),
    ("claude-opus-4-6", "Opus 4.6", "May 2025"),
    ("claude-opus-4-7", "Opus 4.7", "January 2026"),
    ("claude-opus-4-8", "Opus 4.8", "January 2026"),
    ("claude-opus-5", "Opus 5", "May 2026"),
    ("claude-opus-5-5", "Opus 5.5", "June 2026"),
    ("claude-opus-5-6", "Opus 5.6", "October 2026"),
    ("claude-fable-5", "Fable 5", "January 2026"),
    ("claude-fable-5-1", "Fable 5.1", "June 2026"),
    ("claude-fable-5-2", "Fable 5.2", "June 2026"),
    ("claude-mythos-5", "Mythos 5", "January 2026"),
    ("claude-mythos-5-1", "Mythos 5.1", "June 2026"),
    ("claude-mythos-5-2", "Mythos 5.2", "June 2026"),
];

// ----------------------------------------------------------------------------- regexes

static BRACKET_TAIL: Lazy = Lazy::new(|| re(r"\[[^\]]*\]$", ""));
static DATE_TAIL: Lazy = Lazy::new(|| re(r"-\d{8}$", ""));
static ONE_M: Lazy = Lazy::new(|| re(r"\[1m\]$", "i"));
static CTRL: Lazy = Lazy::new(|| re(r"[\x00-\x1f]", ""));
static CWD_HEAD: Lazy = Lazy::new(|| re(r"^([A-Za-z]:[\\/]|\\\\|~[\\/]|\/|\.\/|\.\.\/)", ""));
static BACKSLASH: Lazy = Lazy::new(|| re(r"\\", "g"));
static TRAIL_SLASH: Lazy = Lazy::new(|| re(r"\/+$", ""));
static NON_SLUG: Lazy = Lazy::new(|| re(r"[^A-Za-z0-9._]+", "g"));
static DASHES: Lazy = Lazy::new(|| re(r"-+", "g"));
static EDGE_DASH: Lazy = Lazy::new(|| re(r"^-|-$", "g"));
static MEMORY_SECTION: Lazy = Lazy::new(|| re(r"\n# Memory\n[\s\S]*?(?=\n# Environment\n)", ""));
static SEMVER: Lazy = Lazy::new(|| re(r"(\d+\.\d+\.\d+)", ""));

fn replace(r: &Lazy, s: &str, with: &str) -> String {
    lossy(&r.replace(&w(s), &w(with)))
}

fn test(r: &Lazy, s: &str) -> bool {
    r.test(&w(s))
}

/// `String(v || '')`.
fn s_or(v: Option<&Value>) -> String {
    if truthy(v) {
        to_js_string(v)
    } else {
        String::new()
    }
}

fn get<'a>(v: Option<&'a Value>, k: &str) -> Option<&'a Value> {
    v.and_then(|x| x.as_object()).and_then(|m| m.get(k))
}

// ----------------------------------------------------------------------------- official texts

/// `parseCliVersion(input)`.
fn parse_cli_version(input: Option<&Value>) -> String {
    match input {
        None | Some(Value::Null) => return T.official_cli_version.clone(),
        Some(Value::String(s)) if s.is_empty() => return T.official_cli_version.clone(),
        _ => {}
    }
    let u = w(&to_js_string(input));
    SEMVER
        .find(&u)
        .and_then(|m| m.get(&u, 1).map(lossy))
        .unwrap_or_else(|| T.official_cli_version.clone())
}

/// `sanitizeInboundCwd(raw)`.
fn sanitize_inbound_cwd(raw: Option<&Value>) -> String {
    let mut v = trim(&s_or(raw)).to_owned();
    if (v.starts_with('\'') && v.ends_with('\'') || v.starts_with('"') && v.ends_with('"'))
        && !v.is_empty()
    {
        // `value.slice(1, -1)`: a single quote character slices to ''.
        let inner = if v.len() >= 2 { &v[1..v.len() - 1] } else { "" };
        v = trim(inner).to_owned();
    }
    if v.is_empty() || len16(&v) > 512 {
        return String::new();
    }
    if test(&CTRL, &v) || !test(&CWD_HEAD, &v) {
        return String::new();
    }
    v
}

/// `officialProjectSlug(cwd)`.
fn official_project_slug(cwd: &str) -> String {
    let n = replace(&TRAIL_SLASH, &replace(&BACKSLASH, cwd, "/"), "");
    let s = replace(
        &EDGE_DASH,
        &replace(&DASHES, &replace(&NON_SLUG, &n, "-"), "-"),
        "",
    );
    if s.is_empty() {
        return s;
    }
    if s.starts_with('-') {
        s
    } else {
        format!("-{s}")
    }
}

/// `canonicalPromptModel(model)`.
fn canonical_prompt_model(model: &str) -> String {
    let mut id = trim(model).to_lowercase();
    if let Some(i) = id.rfind('/') {
        id = id[i + 1..].to_owned();
    }
    let id = replace(&DATE_TAIL, &replace(&BRACKET_TAIL, &id, ""), "");
    if id == "claude-opus-4" {
        "claude-opus-4-0".to_owned()
    } else {
        id
    }
}

/// `officialModelLine(model, { oneM })`.
fn official_model_line(model: &str, one_m: bool) -> String {
    let raw = canonical_prompt_model(model);
    if raw == "auto" {
        return "You are powered by the model auto.".to_owned();
    }
    let exact = format!("{raw}{}", if one_m { "[1m]" } else { "" });
    match MODEL_SENTENCE_CATALOG.iter().find(|(k, _, _)| *k == raw) {
        None => format!("You are powered by the model {exact}."),
        Some((_, name, cutoff)) => format!(
            "You are powered by the model named {name}{}. The exact model ID is {exact}. Assistant knowledge cutoff is {cutoff}.",
            if one_m { " (1M context)" } else { "" }
        ),
    }
}

/// `resolveGuidanceTemplate(model)`.
fn resolve_guidance_template(model: &str) -> String {
    let id = if model.is_empty() {
        String::new()
    } else {
        canonical_prompt_model(model)
    };
    let delta = (!id.is_empty())
        .then(|| T.deltas.get(&id))
        .flatten()
        .filter(|d| truthy(Some(d)));
    let Some(delta) = delta else {
        return T.guidance.clone();
    };
    let field = |k: &str| {
        get(Some(delta), k)
            .filter(|v| truthy(Some(v)))
            .map(|v| to_js_string(Some(v)))
    };
    let mut text = T.guidance_base.clone();
    if let Some(p) = field("prefix") {
        text = format!("{p}\n\n{text}");
    }
    if let Some(a) = field("after_confirm") {
        if let Some(idx) = text.find(CONFIRM_ANCHOR) {
            let pos = idx + CONFIRM_ANCHOR.len();
            text = format!("{}\n\n{a}{}", &text[..pos], &text[pos..]);
        }
    }
    if let Some(s) = field("suffix") {
        text = format!("{text}\n\n{s}");
    }
    text
}

/// `renderOfficial303Guidance({ cwd, entrypoint, model })`.
fn render_official_303_guidance(cwd: Option<&Value>, entrypoint: &str, model: &str) -> String {
    let home = sanitize_inbound_cwd(cwd);
    let slug = official_project_slug(&home);
    let mut text = resolve_guidance_template(model);
    let mem = if !home.is_empty() && !slug.is_empty() {
        format!("{home}/.claude/projects/{slug}/memory/")
    } else {
        String::new()
    };
    if !mem.is_empty() {
        text = text.replacen("{{memory_dir}}", &mem, 1);
    } else {
        text = replace(&MEMORY_SECTION, &text, "");
    }
    if entrypoint != "cli" {
        text = text.replacen(INTERACTIVE_GUIDANCE_BULLET, "", 1);
    }
    text
}

/// `buildOfficial303Environment(env)`.
fn build_official_303_environment(env: Option<&Value>) -> String {
    let cwd = sanitize_inbound_cwd(get(env, "cwd"));
    let os_v = trim(&s_or(get(env, "osVersion"))).to_owned();
    let os = if !os_v.is_empty() {
        os_v
    } else if truthy(get(env, "kernel")) {
        format!("Linux {}", to_js_string(get(env, "kernel")))
    } else {
        String::new()
    };
    let or = |k: &str, d: &str| {
        let s = trim(&s_or(get(env, k))).to_owned();
        if s.is_empty() { d.to_owned() } else { s }
    };
    let mut lines = vec!["# Environment".to_owned(), T.env_intro.clone()];
    if !cwd.is_empty() {
        lines.push(format!(" - Primary working directory: {cwd}"));
    }
    lines.push(format!(
        " - Is a git repository: {}",
        get(env, "git") == Some(&Value::Bool(true))
    ));
    lines.push(format!(" - Platform: {}", or("platform", "linux")));
    lines.push(format!(" - Shell: {}", or("shell", "bash")));
    if !os.is_empty() {
        lines.push(format!(" - OS Version: {os}"));
    }
    lines.push(T.env_untrusted.clone());
    lines.join("\n")
}

// ----------------------------------------------------------------------------- persona preview

static PREVIEW_GZ: &[u8] = include_bytes!("../../assets/persona-preview-texts.json.gz");

/// The two constants only the console preview needs (tests/golden/gen/extract-preview-texts.mjs).
struct PreviewTexts {
    full_agent_prompt_321: String,
    context_management: String,
}

static PT: LazyLock<PreviewTexts> = LazyLock::new(|| {
    let mut raw = String::new();
    let _ = flate2::read::GzDecoder::new(PREVIEW_GZ).read_to_string(&mut raw);
    let v: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    PreviewTexts {
        full_agent_prompt_321: s("official_321_full_agent_prompt"),
        context_management: s("official_context_management"),
    }
});

/// official-profiles.mjs:128 / :137.
const FULL_PROMPT_OPUS: [&str; 5] = [
    "claude-opus-4-0",
    "claude-opus-4-1",
    "claude-opus-4-5",
    "claude-opus-4-6",
    "claude-opus-4-7",
];
const LEAN_5_5_MODELS: [&str; 3] = ["claude-sonnet-5-6", "claude-sonnet-5-5", "claude-haiku-5-5"];

/// `officialPromptShape(model)` (official-profiles.mjs:145): `full` or `lean`.
pub fn official_prompt_shape(model: &str) -> &'static str {
    let id = canonical_prompt_model(model);
    if id.is_empty() {
        return "full";
    }
    if id == "claude-mythos-5" || LEAN_5_5_MODELS.contains(&id.as_str()) {
        return "lean";
    }
    if id.contains("claude-3-")
        || id.contains("haiku")
        || id.contains("sonnet")
        || FULL_PROMPT_OPUS.contains(&id.as_str())
    {
        return "full";
    }
    "lean"
}

static ENV_TOKEN: Lazy = Lazy::new(|| re(r"^[A-Za-z0-9._+/-]+$", ""));
static DN_FABLE_52: Lazy = Lazy::new(|| re(r"fable-5[-.]2", "i"));
static DN_FABLE_51: Lazy = Lazy::new(|| re(r"fable-5[-.]1", "i"));
static DN_FABLE_5: Lazy = Lazy::new(|| re(r"fable-5", "i"));
static DN_OPUS_56: Lazy = Lazy::new(|| re(r"opus-5(?:[-.]6)(?=-|$)", "i"));
static DN_OPUS_55: Lazy = Lazy::new(|| re(r"opus-5(?:[-.]5)(?=-|$)", "i"));
static DN_OPUS_5: Lazy = Lazy::new(|| re(r"opus-5", "i"));
static DN_SONNET_56: Lazy = Lazy::new(|| re(r"sonnet-5(?:[-.]6)(?=-|$)", "i"));
static DN_SONNET_55: Lazy = Lazy::new(|| re(r"sonnet-5-5(?:-|$)", "i"));
static DN_SONNET_5: Lazy = Lazy::new(|| re(r"sonnet-5", "i"));
static DN_HAIKU_55: Lazy = Lazy::new(|| re(r"haiku-5(?:-5|\.5)(?=-|$)", "i"));
static DN_HAIKU_45: Lazy = Lazy::new(|| re(r"haiku-4-5", "i"));
static DN_OPUS: Lazy = Lazy::new(|| re(r"opus", "i"));
static DN_SONNET: Lazy = Lazy::new(|| re(r"sonnet", "i"));
static DN_HAIKU: Lazy = Lazy::new(|| re(r"haiku", "i"));
static CUTOFF_56: Lazy = Lazy::new(|| re(r"(?:opus-5[-.]6|sonnet-5[-.]6)(?=-|$)", "i"));
static CUTOFF_55: Lazy = Lazy::new(|| re(r"(?:sonnet-5-5|haiku-5-5)(?:-|$)", "i"));

/// official-cc-system-2.1.241.mjs:97 `sanitizeEnvToken(raw, max)`.
fn sanitize_env_token(raw: &str, max: usize) -> String {
    let v = trim(raw).to_owned();
    if v.is_empty() || len16(&v) > max || test(&CTRL, &v) || !test(&ENV_TOKEN, &v) {
        return String::new();
    }
    v
}

/// official-cc-system-2.1.241.mjs:166 `displayNameForModel(modelId)`.
fn display_name_for_model(model_id: &str) -> String {
    let id = model_id.split('[').next().unwrap_or("");
    for (r, name) in [
        (&DN_FABLE_52, "Fable 5.2"),
        (&DN_FABLE_51, "Fable 5.1"),
        (&DN_FABLE_5, "Fable 5"),
        (&DN_OPUS_56, "Opus 5.6"),
        (&DN_OPUS_55, "Opus 5.5"),
        (&DN_OPUS_5, "Opus 5"),
        (&DN_SONNET_56, "Sonnet 5.6"),
        (&DN_SONNET_55, "Sonnet 5.5"),
        (&DN_SONNET_5, "Sonnet 5"),
        (&DN_HAIKU_55, "Haiku 5.5"),
        (&DN_HAIKU_45, "Haiku 4.5"),
        (&DN_OPUS, "Opus"),
        (&DN_SONNET, "Sonnet"),
        (&DN_HAIKU, "Haiku"),
    ] {
        if test(r, id) {
            return name.to_owned();
        }
    }
    if id.is_empty() {
        "Claude".to_owned()
    } else {
        id.to_owned()
    }
}

/// official-cc-system-2.1.241.mjs:242 `buildOverwriteEnvironmentSection({ modelId, timezone, cwd: '' })`
/// with the preview's facts only (no cwd / kernel / OS / platform / locale; git false; shell
/// `unknown`).
fn build_overwrite_environment_preview(model_id: &str, timezone: &str) -> String {
    let tz_value = sanitize_env_token(timezone, 64);
    let model_name = display_name_for_model(model_id);
    let exact = match model_id.split('[').next() {
        Some(e) if !e.is_empty() => e.to_owned(),
        _ => "claude-sonnet-5".to_owned(),
    };
    let os_line = if tz_value.is_empty() {
        String::new()
    } else {
        format!("\n - Timezone: {tz_value}")
    };
    let cutoff = if test(&CUTOFF_56, &exact) {
        "October 2026"
    } else if test(&CUTOFF_55, &exact) {
        "June 2026"
    } else {
        "January 2026"
    };
    format!(
        "# Environment\nYou have been invoked in the following environment: \n - Is a git repository: false\n - Shell: unknown{os_line}\n - You are powered by the model named {model_name}. The exact model ID is {exact}.\n - Assistant knowledge cutoff is {cutoff}.\n - The most recent Claude models are the Claude 5 family and Haiku 5.5. Model IDs \u{2014} Fable 5: 'claude-fable-5', Opus 5.5: 'claude-opus-5-5', Opus 5: 'claude-opus-5', Sonnet 5.5: 'claude-sonnet-5-5', Sonnet 5: 'claude-sonnet-5', Haiku 5.5: 'claude-haiku-5-5', Haiku 4.5: 'claude-haiku-4-5-20251001'. When building AI applications, default to the latest and most capable Claude models.\n - Claude Code is available as a CLI in the terminal, desktop app (Mac/Windows), web app (claude.ai/code), and IDE extensions (VS Code, JetBrains).\n - Fast mode for Claude Code uses Claude Opus with faster output (it does not downgrade to a smaller model). It can be toggled with /fast and is available on Opus 5/4.8.\n\n{}",
        PT.context_management
    )
}

/// crs-persona.mjs:1006 `personaPreviewVars({ timezone, model })`: the real template values of the
/// console's system prompt preview (billing left out; request-scoped values stay placeholders).
/// `timezone` / `model` are the route's validated values.
pub fn persona_preview_vars(timezone: &str, model: &str) -> Value {
    let eff = trim(model).to_owned();
    let eff = if eff.is_empty() {
        "claude-sonnet-5-5".to_owned()
    } else {
        eff
    };
    let shape = official_prompt_shape(&eff);
    let full = shape == "full";
    let empty_cwd = json!("");
    // `buildOfficialEnvironmentSection(env, { sourceTexts: [], contextManagement: false })` with
    // `env = { timezone, modelId }`: the timezone is a fact → `buildEnvironmentFromFacts`.
    let tz = sanitize_env_token(timezone, 64);
    let tz = if tz.is_empty() { "UTC".to_owned() } else { tz };
    let env_timezone_only = format!("# Environment\n - Timezone: {tz}");
    // `buildOfficialContinuationText(env, [], { overwrite: true })`: no cwd, so no memory dir.
    let env_official = format!(
        "{}\n\n{}",
        T.continuation,
        build_overwrite_environment_preview(&eff, timezone)
    );
    let guidance = render_official_303_guidance(Some(&empty_cwd), "cli", &eff);
    let env = json!({ "timezone": timezone, "modelId": eff });
    let mut o = Map::new();
    o.insert("identity".into(), json!(T.cli_system));
    o.insert("identity_cli".into(), json!(T.cli_system));
    o.insert("identity_compact".into(), json!(T.compact_identity));
    o.insert("reporting".into(), json!(T.reporting));
    o.insert("dynamic_boundary".into(), json!(DYNAMIC_BOUNDARY));
    o.insert("agent_expansion".into(), json!(T.agent_expansion));
    o.insert("agent_official".into(), json!(T.agent_prompt_303));
    o.insert("env_timezone_only".into(), json!(env_timezone_only));
    o.insert("env_official".into(), json!(env_official));
    o.insert(
        "timezone".into(),
        json!(if timezone.is_empty() { "" } else { timezone }),
    );
    o.insert("model".into(), json!(eff));
    o.insert("prompt_shape".into(), json!(shape));
    o.insert("cli_version".into(), json!(parse_cli_version(None)));
    o.insert(
        "main_prompt_303".into(),
        json!(if full {
            PT.full_agent_prompt_321.clone()
        } else {
            format!("{}{guidance}", T.harness)
        }),
    );
    o.insert(
        "harness_303".into(),
        json!(if full {
            PT.full_agent_prompt_321.clone()
        } else {
            T.harness.clone()
        }),
    );
    o.insert(
        "guidance_303".into(),
        json!(if full { String::new() } else { guidance }),
    );
    o.insert(
        "env_303".into(),
        json!(build_official_303_environment(Some(&env))),
    );
    o.insert(
        "env_instructions_303".into(),
        json!(T.env_instructions.clone().unwrap_or_default()),
    );
    o.insert(
        "env_timezone".into(),
        json!(format!(" - Timezone: {timezone}")),
    );
    o.insert("env_locale".into(), json!(" - Language: en-US"));
    o.insert(
        "model_sentence".into(),
        json!(official_model_line(&eff, test(&ONE_M, &eff))),
    );
    Value::Object(o)
}
