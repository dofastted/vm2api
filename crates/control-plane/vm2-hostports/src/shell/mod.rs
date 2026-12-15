//! The slot terminal's three shell texts, byte for byte from `src/lib/vm/slot-shell.mjs`
//! (goldens: `tests/shell_texts_golden.rs` against the real Node module):
//!
//! * **startup**: [`panel_shell_launch`] (`panelShellLaunch`) — the `/bin/sh -c` launcher and the
//!   session rcfile;
//! * **boot info**: [`SYSTEM_FACTS_RC`] — the live 系统特征 block the rcfile prints (stored as
//!   `system_facts.sh`, the exact `SYSTEM_FACTS_RC` string);
//! * **cleanup**: [`REAP_SCRIPT`] — HUP/KILL every process carrying the session marker.
//!
//! The native login launcher and its read-back are vm2-oauth's `native_login` (already ported).

/// `SESSION_ENV`.
pub const SESSION_ENV: &str = "KIN_PANEL_SHELL";
/// `RC_ENV`.
pub const RC_ENV: &str = "KIN_PANEL_RC";

/// `SYSTEM_FACTS_RC` (slot-shell.mjs:73-251).
pub const SYSTEM_FACTS_RC: &str = include_str!("system_facts.sh");

/// `REAP_SCRIPT` (slot-shell.mjs:300): `$1` = session token, `$2` = the session's CLI path.
pub const REAP_SCRIPT: &str = r#"for d in /proc/[0-9]*; do tr '\0' '\n' < "$d/environ" 2>/dev/null | grep -qx "KIN_PANEL_SHELL=$1" || continue; cmd=$(tr '\0' ' ' < "$d/cmdline" 2>/dev/null || true); case "$cmd" in *cli-node*|*"$2"*) kill -KILL "${d#/proc/}" 2>/dev/null || true ;; *) kill -HUP "${d#/proc/}" 2>/dev/null || true ;; esac; done; exit 0"#;

/// `panelShellLaunch` result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellLaunch {
    pub cmd: Vec<String>,
    pub rc: String,
}

/// `panelShellLaunch(cliBin, { homeDir })`; `Err` = Node's thrown message.
pub fn panel_shell_launch(cli_bin: &str, home_dir: Option<&str>) -> Result<ShellLaunch, String> {
    if !cli_bin.starts_with('/') || cli_bin.contains(['\n', '\r', '\0']) {
        return Err("invalid Claude CLI path".into());
    }
    // `String(homeDir || DEFAULT_SLOT_HOME)`.
    let safe_home = home_dir
        .filter(|h| !h.is_empty())
        .unwrap_or(vm2_slot::kind::DEFAULT_SLOT_HOME);
    if !safe_home.starts_with('/')
        || safe_home.contains(['\n', '\r', '\0', '\'', '"', '$', '\\', '`'])
    {
        return Err("invalid slot home path".into());
    }
    let q = format!("'{}'", cli_bin.replace('\'', r"'\''"));
    let rc = [
        r#"if [ -n "${BASH_VERSION:-}" ]; then [ -f /etc/bash.bashrc ] && . /etc/bash.bashrc; [ -f ~/.bashrc ] && . ~/.bashrc; fi"#.to_string(),
        "unalias claude cc usage /usage 2>/dev/null || true".to_string(),
        format!(r#"export HOME="${{HOME:-{safe_home}}}""#),
        r#"export CLAUDE_CONFIG_DIR="${CLAUDE_CONFIG_DIR:-$HOME/.claude}""#.to_string(),
        "unset CLAUDE_CODE_VERSION CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC ANTHROPIC_BASE_URL ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN CLAUDE_CODE_OAUTH_TOKEN CLAUDE_CODE_OAUTH_REFRESH_TOKEN".to_string(),
        "export USER_TYPE=external".to_string(),
        r#"mkdir -p "$CLAUDE_CONFIG_DIR""#.to_string(),
        r#"if [ ! -e "$HOME/.claude.json" ] && [ -f "$CLAUDE_CONFIG_DIR/.claude.json" ]; then ln -s .claude/.claude.json "$HOME/.claude.json" 2>/dev/null || true; fi"#.to_string(),
        format!(
            r#"claude() {{ case "$1:$2" in auth:login|setup-token:*) echo "请在面板账号页重新授权，再使用 /sync 同步凭证" >&2; return 2 ;; esac; export HOME="${{HOME:-{safe_home}}}"; export CLAUDE_CONFIG_DIR="${{CLAUDE_CONFIG_DIR:-$HOME/.claude}}"; if [ -x {q} ]; then {q} "$@"; else echo "原生 Claude Code 未安装，请同步客户端" >&2; return 127; fi; }}"#
        ),
        r#"cc() { claude "$@"; }"#.to_string(),
        r#"usage() { claude /usage "$@"; }"#.to_string(),
        r#"if [ -n "${BASH_VERSION:-}" ]; then eval '/usage() { usage "$@"; }'; fi"#.to_string(),
        r#"if [ -n "${BASH_VERSION:-}" ]; then PS1='\[\e]133;A\a\]'"${PS1:-$ }"; PS0=$(printf '\033]133;C\007'); else PS1="$(printf '\033]133;A\007')${PS1:-$ }"; fi"#.to_string(),
        SYSTEM_FACTS_RC.to_string(),
        r#"rm -f "$KIN_PANEL_RCFILE""#.to_string(),
    ]
    .join("\n");
    Ok(ShellLaunch {
        cmd: vec![
            "/bin/sh".into(),
            "-c".into(),
            format!(
                r#"rc=$(mktemp) && printf '%s\n' "${RC_ENV}" > "$rc" && export KIN_PANEL_RCFILE=$rc && if command -v bash >/dev/null 2>&1; then exec bash --rcfile "$rc" -i; fi; ENV=$rc exec sh -i"#
            ),
        ],
        rc,
    })
}

/// The reap argv (`['/bin/sh', '-c', REAP_SCRIPT, 'reap', token, sessionCli]`).
pub fn reap_argv(token: &str, session_cli: &str) -> Vec<String> {
    vec![
        "/bin/sh".into(),
        "-c".into(),
        REAP_SCRIPT.into(),
        "reap".into(),
        token.into(),
        session_cli.into(),
    ]
}
