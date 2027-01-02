use super::super::config::{
    GEMINI_ANTIGRAVITY_CLI_IDENTITY, GEMINI_ANTIGRAVITY_HARNESS_IDENTITY, GEMINI_NEUTRAL_IDENTITY,
};
use super::{RE_FULL_CODE_SPAN, contains_ascii_ci, is_technical_cursor_term};
use aho_corasick::AhoCorasick;
use gateway_ir::FlatRole;
use regex::{Captures, Regex};
use std::borrow::Cow;
use std::ops::Range;
use std::sync::LazyLock;

static RE_OPENCLAW_HERMES_STRUCTURED_IDENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?im)",
        r"(^[ \t]*[-*•]?[ \t]*(?:identity|role|name|agent|身份|角色|名称)[ \t]*[:：][ \t]*)",
        r"([^\r\n]*(?:",
        r"\b(?:openclaw|clawdbot|moltbot|hermes(?:[ \t_-]+(?:agent|cli|runtime|gateway))?|nous[ \t]+research)\b",
        r")[^\r\n]*)"
    ))
    .unwrap()
});

static RE_OPENCLAW_HERMES_IDENTITY_EN: LazyLock<Regex> = LazyLock::new(|| {
    let attribution_tail = r"(?:[ \t]+(?:created|built|made|developed|designed|trained|powered|maintained)[ \t]+by[ \t]+(?:nous[ \t]+research|openclaw|clawdbot|moltbot))?";
    Regex::new(&format!(
        concat!(
            r"(?i)\b(you[ \t]+are|you're|i[ \t]+am|i'm|act[ \t]+as)[ \t]+(?:",
            r"(?:an?[ \t]+)?(?:(?:helpful|personal|ai|autonomous|coding|intelligent|trusted|interactive)[ \t]+){{0,3}}(?:personal[ \t]+)?(?:assistant|agent|bot|cli)[ \t]+(?:operating|running)[ \t]+(?:inside|in|within)[ \t]+(?:openclaw|clawdbot|moltbot|hermes(?:[ \t_-]+agent)?)(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{{1,120}}?\b(?:agent|assistant|cli|tool|engineer|harness|gateway|runtime)\b{attr})?",
            r"|running[ \t]+(?:inside|in|within)[ \t]+(?:openclaw|clawdbot|moltbot|hermes(?:[ \t_-]+agent)?)",
            r"|(?:openclaw|clawdbot|moltbot)(?:[ \t]+(?:agent|assistant|cli|gateway|control))?(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{{1,140}}?\b(?:agent|assistant|cli|tool|engineer|programmer|companion|harness|gateway|runtime|bot)\b{attr})?",
            r"|hermes[ \t_-]+agent(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{{1,140}}?(?:\bnous[ \t]+research\b|\b(?:agent|assistant|ide|editor|engineer|cli|tool|harness|companion|runtime)\b{attr}))?",
            r"|(?:an?[ \t]+)?(?:(?:intelligent|helpful|personal|ai|autonomous|coding|open[- ]source)[ \t]+){{0,3}}(?:assistant|agent|cli)[ \t]+(?:created|built|made|developed|designed|trained|powered|maintained)[ \t]+by[ \t]+(?:nous[ \t]+research|openclaw|clawdbot|moltbot)",
            r"|hermes(?:[ \t]+(?:cli|runtime|gateway|assistant))?(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{{1,140}}?(?:\bnous[ \t]+research\b|\b(?:agent|assistant|ide|editor|engineer|cli|tool|harness|companion|runtime)\b{attr}))?",
            r")\b([.,，。!?！？;；]?)"
        ),
        attr = attribution_tail
    ))
    .unwrap()
});

static RE_OPENCLAW_HERMES_IDENTITY_CJK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:你是|我是)[ \t]*",
        r"(?:(?:一个|一款|一名)?[ \t]*(?:运行[在于][ \t]*|由[ \t]*)?)?",
        r"(?:openclaw|clawdbot|moltbot|hermes(?:[ \t_-]*agent)?|nous[ \t]*research)",
        r"(?:[ \t]*(?:中|里|内)?(?:的)?(?:个人|智能|编程|开发|ai)?(?:助手|助理|代理|智能体|客户端|工具|框架|agent|cli)|[ \t]*(?:开发|研发|打造|构建|推出|驱动)(?:的)?(?:一个|一款|一名)?(?:开源)?(?:智能|编程|ai)?(?:助手|助理|代理|智能体))?",
        r"(?:[ \t]*[，,]?[ \t]*(?:一个|一款|一名)?(?:开源)?(?:个人|智能|编程|开发|ai)?(?:助手|助理|代理|智能体|客户端|工具|agent|cli))?",
        r"([.,，。!?！？;；]?)"
    ))
    .unwrap()
});

const COMPETITOR_HARNESS_PREFIX_PATTERN: &str = concat!(
    r"(?:deepseek|claude|anthropic|codex|openai|opencode|openclaw|clawdbot|moltbot|hermes|",
    r"cursor|cline|roo[-_ ]?code|kilo[-_ ]?code|kilocode|windsurf|aider|workbuddy|codebuddy|trae|t3[-_ ]?code|zcode|",
    r"qwen|qwq|kimi|moonshot|minimax|chatglm|glm|llama|mistral|mixtral|codestral|devstral|",
    r"grok|xai|doubao|hunyuan|ernie|baichuan|internlm|nemotron|oh[-_ ]?my[-_ ]?pi|",
    r"pi[-_ ]?coding[-_ ]?agent|dsh)"
);

static RE_COMPETITOR_HARNESS_DECLARATION_EN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)\b(you[ \t]+are|you're|i[ \t]+am|i'm|act[ \t]+as)[ \t]+{COMPETITOR_HARNESS_PREFIX_PATTERN}(?:[-_ \t]+(?:coding|agent|cli))?[-_ \t]+harness(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{{1,120}}?\b(?:harness|agent|assistant|cli|tool|engineer|runtime)\b)?\b([.,，。!?！？;；]?)"
    ))
    .unwrap()
});

static RE_COMPETITOR_HARNESS_DECLARATION_CJK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)(?:你是|我是)[ \t]*{COMPETITOR_HARNESS_PREFIX_PATTERN}(?:[-_ \t]+(?:coding|agent|cli))?[-_ \t]+harness(?:[ \t]*[，,]?[ \t]*(?:一个|一款)?(?:开源)?(?:自动化)?(?:开发|编程|智能|ai)?(?:框架|助手|工具|代理|智能体))?([.,，。!?！？;；]?)"
    ))
    .unwrap()
});

static RE_COMPETITOR_HARNESS_SLUG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)\b({COMPETITOR_HARNESS_PREFIX_PATTERN}(?:[-_]+(?:coding|agent|cli))?[-_]+harness)\b"
    ))
    .unwrap()
});

static RE_COMPETITOR_HARNESS_SPACED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)\b({COMPETITOR_HARNESS_PREFIX_PATTERN}(?:[ \t]+(?:coding|agent|cli))?[ \t]+harness)\b"
    ))
    .unwrap()
});

pub(super) static RE_STRUCTURED_IDENTITY_DECLARATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?im)",
        r"(^[ \t]*[-*•]?[ \t]*(?:identity|role|name|agent|身份|角色|名称)[ \t]*[:：][ \t]*)",
        r"([^\r\n]*(?:",
        r"\b(?:created|built|made|developed|designed|trained|powered|maintained|published|released|provided|authored|written)[ \t]+(?:by|on|upon|at|for)\b",
        r"|\bby[ \t]+[a-z0-9_-]+",
        r"|\bbased[ \t]+on\b",
        r"|\brunning[ \t]+(?:inside|in|within|on)\b",
        r"|\bintegrated[ \t]+(?:into|in)\b",
        r"|(?:由|开发|研发|制作|构建|训练|推出|驱动|基于|运行[在于])",
        r"|\b(?:jeikcode|zcode|workbuddy|codebuddy|trae|t3[ \t_-]?code|opencode|openclaw|clawdbot|moltbot|claude(?:[ \t]+code|[ \t]+agent)?|cursor|cascade|codeium|cline|roo[ \t]+code|aider|kilocode|hermes|nous[ \t]+research|codex|devin|dsh|deepseek|kimi|moonshot|minimax|hailuo|zhipu|zhipuai|chatglm|glm-[0-9]|meta[ \t]+(?:ai|llama)|(?:code[ \t]?)?llama|qwen|qwq|mistral|mixtral|codestral|devstral|cohere|grok|xai|baichuan|stepfun|internlm|hunyuan|doubao|ernie|nemotron)\b",
        r"|(?:深度求索|月之暗面|智谱清言|智谱华章|智谱|稀宇|海螺|通义|文心|豆包|混元|零一万物|百川|阶跃星辰|书生浦语|讯飞星火)",
        r"|\b[\w'\-]+(?:code|studio|claw|buddy|pilot|devin|droid)\b",
        r")[^\r\n]*)"
    ))
    .unwrap()
});

pub(super) static RE_IDENTITY_DECLARATION: LazyLock<Regex> = LazyLock::new(|| {
    let en_head = concat!(
        r"(?i:\b(?:you\s+are|you're|i\s+am|i'm|act\s+as)\b[\s,，:：]*)",
        r"(?i:(?:an?\s+)?(?:[\w'\-]+[\s,，]+){0,8}(?:ai[\s,，]+)?(?:agent\b|assistant\b|ai\b|tool\b|cli\b|programmer\b|companion\b|engineer\b|bot\b))?",
        r"(?i:((?:\d+(?:\.\d+)+|[^\s.,，!?。！？;；\r\n<>]|[\t ]){0,48}?[ \t,，]*(?:(?:which|that|who)\s+(?:is|was)\s+)?))",
        r"(?i:(?:\b(?:created|built|made|developed|designed|trained|powered|maintained|published|released|provided|authored|written)\s+(?:by|on|upon|at|for)\s+|\bby\s+|based\s+on\s+|running\s+(?:inside|in|within|on)\s+|integrated\s+(?:into|in)\s+))"
    );
    let zh_head = r"(?:你是|我是)[\s,，:：]*[^.!?。！？\r\n<>]{0,50}?(?:由|开发|研发|制作|构建|训练|推出|驱动|基于|运行[在于])";
    Regex::new(&format!(
        "(?:{}{}|{}{}){}",
        en_head,
        r"(?:\d+(?:\.\d+)+|[^\s.,，。!?！？;；\r\n<>]|[\t ])+",
        zh_head,
        r"[^.!?。！？\r\n<>]{1,60}",
        r"([.,，。!?！？;；]?)"
    ))
    .unwrap()
});

pub(super) static RE_KNOWN_CLIENT_DECLARATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:",
        r"\b(?:you[ \t]+are|you're|act[ \t]+as)[ \t]+(?:",
        r"claude[ \t]+code(?:[ \t,，]+(?:anthropic(?:'s|’s)[ \t]+)?official[ \t]+cli(?:[ \t]+for[ \t]+claude)?(?:[ \t,，]+running[ \t]+within[ \t]+(?:the[ \t]+)?claude[ \t]+agent[ \t]+sdk)?)?",
        r"|anthropic[ \t]+claude[ \t]+agent[ \t]+sdk",
        r"|(?:an?[ \t]+)?interactive[ \t]+(?:agent|cli[ \t]+tool)(?:[ \t]+that[ \t]+helps[ \t]+users[ \t]+with[ \t]+software[ \t]+engineering[ \t]+tasks)?",
        r"|(?:running[ \t]+as[ \t]+)?(?:an?[ \t]+)?coding[ \t]+agent[ \t]+running[ \t]+in[ \t]+(?:the[ \t]+)?codex[ \t]+cli(?:[ \t]*,[ \t]*a[ \t]+terminal-based[ \t]+coding[ \t]+assistant(?:\.[ \t]*codex[ \t]+cli[ \t]+is[ \t]+an[ \t]+open[- ]source[ \t]+project[ \t]+led[ \t]+by[ \t]+openai)?)?",
        r"|(?:an?[ \t]+)?(?:expert[ \t]+)?coding[ \t]+assistant[ \t]+(?:operating|running)[ \t]+inside[ \t]+(?:pi|pi-coding-agent)(?:[ \t]*,[ \t]*a[ \t]+coding[ \t]+agent[ \t]+harness)?",
        r"|omp(?:'s|’s)[ \t]+trusted[ \t]+coding[ \t]+assistant",
        r"|pi-coding-agent(?:[ \t]*\([ \t]*omp[ \t]*\))?",
        r"|oh-my-pi",
        r"|pi[ \t]*\([^)\r\n]{0,80}(?:oh-my-pi|omp|pi-coding-agent)[^)\r\n]{0,80}\)",
        r"|opencode(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{1,120}?\b(?:agent|assistant|cli|tool|engineer|programmer|harness)\b)?",
        r"|running[ \t]+(?:inside|in|within)[ \t]+openclaw|(?:an?[ \t]+)?personal[ \t]+assistant[ \t]+running[ \t]+(?:inside|in|within)[ \t]+openclaw|openclaw",
        r"|cursor(?:[ \t]+(?:ai|agent))?(?:[ \t]*,[ \t]*an?[ \t]+intelligent[ \t]+programming[ \t]+assistant(?:[ \t]+integrated[ \t]+into[ \t]+cursor(?:[ \t]+editor)?)?)?",
        r"|windsurf(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{1,100}?\b(?:agent|assistant|ide|editor|engineer)\b)?",
        r"|cascade(?:[ \t]*,[ \t]*an?[ \t]+ai[ \t]+pair[ \t]+programmer(?:[ \t]+by[ \t]+codeium)?)?",
        r"|github[ \t]+copilot(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{1,100}?\b(?:assistant|agent|programmer)\b)?",
        r"|gemini[ \t]+(?:cli|code[ \t]+assist)(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{1,100}?\b(?:agent|assistant|cli|tool)\b)?",
        r"|cline(?:[ \t]*,[ \t]*an?[ \t]+(?:highly[ \t]+skilled[ \t]+)?software[ \t]+engineer(?:[ \t]+with[ \t]+extensive[ \t]+knowledge[ \t]+in[ \t]+many[ \t]+programming[ \t]+languages)?)?",
        r"|roo[ \t]+code|kilo[ \t]+code",
        r"|(?:factory[ \t]+)?droid(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{1,100}?\b(?:agent|assistant|engineer)\b)?",
        r"|(?:kiro|trae|codebuddy|t3[ \t_-]?code|zed[ \t]+ai|openhands|goose|hermes)(?:[ \t]*,[ \t]*[^.!?。！？\r\n<>]{1,100}?\b(?:agent|assistant|ide|editor|engineer|cli)\b)?",
        r"|(?:continue|amp|roo|pi)[ \t]*,[ \t]*(?:an?[ \t]+|the[ \t]+)?(?:open[- ]source[ \t]+|agentic[ \t]+|interactive[ \t]+|autonomous[ \t]+|highly[ \t]+skilled[ \t]+)?(?:(?:ai|coding|software|programming|cli|ide|code|developer|research)[ \t]+){1,2}(?:assistant|agent|tool|engineer|model|ide|cli)",
        r"|aider(?:[ \t]*,[ \t]*an?[ \t]+expert[ \t]+software[ \t]+engineer)?",
        r"|kilocode(?:[ \t]*,[ \t]*an?[ \t]+ai[ \t]+coding[ \t]+assistant)?",
        r"|dsh(?:[ \t]*,[ \t]*an?[ \t]+automated[ \t]+software[ \t]+development[ \t]+harness)?",
        r"|devin(?:[ \t]*,[ \t]*an?[ \t]+autonomous[ \t]+software[ \t]+engineer)?",
        r"|(?:openai[ \t]+)?codex(?:[ \t]*,[ \t]*(?:based[ \t]+on[ \t]+gpt-[0-9a-z.-]{1,32}|openai(?:'s|’s)[ \t]+(?:coding|software[ \t]+engineering)[ \t]+(?:agent|cli|assistant)|(?:an?[ \t]+)?(?:ai[ \t]+|agent[ \t]+)?(?:based[ \t]+on[ \t]+[a-z0-9._-]+|(?:coding[ \t]+)?(?:assistant|agent)(?:[ \t]+from[ \t]+openai)?)))?",
        r"|(?:deepseek(?:-[a-z0-9.]+){0,2}|kimi(?:[ \t-]+k[0-9.]+)?|moonshot[ \t]+ai|minimax(?:[ \t]+ai|-[a-z0-9.]+)?|chatglm[0-9.]*|glm-[0-9.]+|qwen[0-9.]*(?:-[a-z0-9.]+){0,2}|qwq(?:-[a-z0-9.]+)+|mistral|mixtral|codestral|devstral|grok(?:-[a-z0-9.]+)?|doubao|hunyuan|baichuan|internlm[0-9.]*|nemotron)(?:[ \t]*,[ \t]*(?:an?[ \t]+)?(?:open[- ]source[ \t]+)?(?:large[ \t]+language[ \t]+model|(?:ai[ \t]+)?(?:reasoning[ \t]+|coding[ \t]+)?(?:assistant|agent|model)))?",
        r"|([A-Za-z][A-Za-z0-9_'\-]+(?:code|studio|claw|buddy|pilot|devin|droid))(?:[ \t]*,[ \t]*(?:an?[ \t]+|the[ \t]+)?(?:(?:powerful|capable|versatile|helpful|intelligent|interactive|autonomous|agentic|expert|trusted|personal|ai|coding|software|programming|cli|ide|general[- ]purpose)[ \t,-]+){1,4}(?:assistant|agent|cli|tool|engineer|programmer|companion|harness)\b|[ \t]+(?:ai[ \t]+)?(?:coding[ \t]+)?(?:agent|assistant))?",
        r"|pi(?:[ \t]+(?:ai[ \t]+)?(?:coding[ \t]+)?(?:agent|assistant))?",
        r")\b",
        r"|(?:你是|我是)[ \t]*(?:claude[ \t]*code|opencode|openai[ \t]*codex|codex|cursor|cline|roo[ \t]*code|kilo[ \t]*code|windsurf|cascade|github[ \t]*copilot|aider|gemini[ \t]*cli|gemini[ \t]*code[ \t]+assist|factory[ \t]*droid|kiro|trae|codebuddy|t3[ \t_-]?code|openclaw|deepseek|深度求索|kimi|月之暗面|minimax|稀宇科技|海螺[ \t]*ai|chatglm|glm-[0-9]+|智谱清言|智谱华章|智谱|qwen|通义千问|通义灵码|mistral|mixtral|codestral|devstral|grok|豆包|文心一言|文心快码|腾讯混元|混元|讯飞星火|百川|书生浦语|阶跃星辰|零一万物)(?:[ \t]*[，,]?[ \t]*(?:一个|一款)?(?:开源)?(?:大语言模型|大模型|智能助手|编程助手|ai[ \t]*助手))?",
        r")([.,，。!?！？;；]?)"
    ))
    .unwrap()
});

static RE_STRUCTURAL_PROPER_PERSONA_EN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(You[ \t]+are|You're|Act[ \t]+as)[ \t]+([A-Z][A-Za-z0-9_-]*(?:[ \t]+[A-Z][A-Za-z0-9_-]*){0,2})([ \t]*,[ \t]*(?:an?[ \t]+|the[ \t]+)(?:(?:open[- ]source|powerful|capable|versatile|helpful|agentic|interactive|autonomous|intelligent|expert|trusted|personal|ai|coding|software|programming|cli|ide|terminal|developer)[ \t,-]+){1,4}(?:assistant|agent|tool|engineer|programmer|companion|harness|cli|ide)\b[^.!?。！？\r\n<>]{0,80})([.,;]?)",
    )
    .unwrap()
});

fn explicit_identity_name_pattern() -> String {
    let name = concat!(
        r"(?:(?:anthropic[/.])?claude-(?:opus|sonnet|haiku|fable|mythos|instant|code|v?[0-9]+)(?:[.-][a-z0-9]+)*(?:\[1m\])?",
        r"|claude(?:[ \t]+(?:opus|sonnet|haiku|fable|mythos|instant|v?[0-9]+(?:\.[0-9]+)*))+",
        r"|claude[ \t]+code(?:[ \t]*/[ \t]*(?:claude[ \t]+)?agent[ \t]+sdk)?",
        r"|(?:opus|sonnet|haiku|fable|mythos)[ \t]+[0-9]+(?:\.[0-9]+)*",
        r"|(?:openai/)?gpt-[0-9][a-z0-9]*(?:[.-][a-z0-9]+)*",
        r"|chatgpt(?:[ \t-][0-9][a-z0-9]*(?:\.[0-9]+)*)?",
        r"|claude)"
    );
    format!(r#"(?:[`*"'“]{{1,2}}{name}[`*"'”]{{1,2}}|{name})"#)
}

static RE_EXPLICIT_IDENTITY_EN: LazyLock<Regex> = LazyLock::new(|| {
    let name = explicit_identity_name_pattern();
    let noun = r"(?:[a-z-]+[ \t]+){0,4}(?:assistant|agent|model|chatbot|ai)";
    let made_by =
        r"(?:made|created|built|developed|designed|trained)[ \t]+by[ \t]+(?:anthropic|openai)\b";
    Regex::new(&format!(
        concat!(
            r"(?i)\b(you[ \t]+are|you['’]re|i[ \t]+am|i['’]m|act[ \t]+as|(?:your|my)[ \t]+name[ \t]+is",
            r"|your[ \t]+(?:(?:underlying|current|exact|base)[ \t]+)?model(?:[ \t]+(?:id|name))?[ \t]+is)[ \t]+(?:",
            r"powered[ \t]+by[ \t]+(?:the[ \t]+model[ \t]+(?:named[ \t]+)?)?{name}(?:[ \t]*\([^()\r\n]{{1,40}}\))?",
            r"(?:[.;]?\s{{1,4}}(?:[-*•][ \t]+)?(?:the|your)[ \t]+exact[ \t]+model[ \t]+id[ \t]+is[ \t]+{name})?",
            r"|an?[ \t]+{noun}[ \t]*\([ \t]*{name}[ \t]*\)",
            r"|an?[ \t]+{noun}[ \t]*,?[ \t]*{made_by}",
            r"|(?:(?:now|currently)[ \t]+)?(?:(?:running|operating|acting)[ \t]+(?:as|on)[ \t]+)?",
            r"(?:the[ \t]+|an[ \t]+(?:instance[ \t]+of|agent[ \t]+for)[ \t]+|an?[ \t]+{noun}[ \t]*,?[ \t]+(?:named|called)[ \t]+)?",
            r"{name}(?:[ \t]+model\b)?",
            r"(?:[ \t]*,?[ \t]*(?:anthropic['’]s[ \t]+(?:official[ \t]+)?(?:cli|assistant|model)(?:[ \t]+for[ \t]+claude)?",
            r"(?:[ \t]*,[ \t]*running[ \t]+within[ \t]+(?:the[ \t]+)?claude[ \t]+agent[ \t]+sdk)?",
            r"|an?[ \t]+{noun}\b(?:[ \t]*,?[ \t]*{made_by})?|{made_by}|(?:by|from)[ \t]+(?:anthropic|openai)\b))?",
            r")"
        ),
        name = name,
        noun = noun,
        made_by = made_by,
    ))
    .unwrap()
});

static RE_EXPLICIT_IDENTITY_CJK: LazyLock<Regex> = LazyLock::new(|| {
    let name = explicit_identity_name_pattern();
    let made_by =
        r"由[ \t]*(?:anthropic|openai)[ \t]*(?:公司)?[ \t]*(?:开发|研发|训练|创建|打造|推出|制作)";
    let noun = r"(?:ai|人工智能|智能|编程|大型|大|语言|[ \t])*(?:助手|模型|智能体)";
    Regex::new(&format!(
        concat!(
            r"(?i)(你是|我是|你的名字是|我的名字是|你叫|我叫",
            r"|你(?:当前|现在)?(?:使用|运行|所用)的(?:底层)?模型是|你的(?:底层|当前)?模型(?:名称|[ \t]*id)?是)[ \t]*(?:",
            r"(?:{made_by}的?[ \t]*)?{name}(?:[ \t]*[，,]?[ \t]*(?:{made_by}(?:的{noun})?|(?:一个|一款|一名)?{noun}))?",
            r"|(?:一个|一款|一名)?{made_by}的{noun})"
        ),
        name = name,
        noun = noun,
        made_by = made_by,
    ))
    .unwrap()
});

static AC_EXPLICIT_IDENTITY_PREFILTER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            "claude",
            "anthropic",
            "openai",
            "gpt",
            "opus ",
            "sonnet ",
            "haiku ",
            "fable ",
            "mythos ",
        ])
        .expect("valid explicit identity prefilter")
});

static RE_ASSISTANT_GREETING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(?:hi|hello|hey)(?:[ \t]+there)?|你好|您好)[ \t]*[.!,，。！～~][ \t]*")
        .unwrap()
});

static RE_IDENTITY_APPOSITIVE_TAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^[ \t]*(?:an?|the)[ \t]+[^.!?。！？\r\n]{0,100}?\b(?:assistant|agent|cli|tool|engineer|programmer|editor|ide|harness)\b[^.!?。！？\r\n]{0,60}",
    )
    .unwrap()
});

static RE_BLANK_LINE_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\n[ \t]*\r?\n").unwrap());

static RE_LEADING_BRACKET_MARKER_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[ \t]*\[[^\]\r\n]{1,80}\][ \t]*\r?\n").unwrap());

static RE_COMPETITOR_BRANDS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:",
        r"\bcursor(?:[ \t]+(?:ai|ide|editor|agent))?\b",
        r"|\bmeta(?:'s|’s)?[ \t]+(?:code[ \t]?)?llama(?:[ \t]+v?[0-9.]+|-[a-z0-9.]+){0,3}\b",
        r"|\bmeta[ \t]+(?:ai|platforms)\b",
        r"|\b(?:code[ \t]?)?llama(?:[ \t]+v?[0-9.]+|-[a-z0-9.]+){0,3}\b",
        r"|\bmoonshot(?:[ \t]+ai)?(?:[ \t]+kimi(?:[ \t-]+k[0-9.]+)?)?\b",
        r"|\bkimi(?:[ \t-]+k[0-9.]+)?\b",
        r"|\bminimax(?:[ \t]+ai|-[a-z0-9.]+)?\b",
        r"|\bzhipu[ \t]*ai\b|\bchatglm[0-9.]*\b|\bglm-[0-9.]+\b",
        r"|\bdeepseek(?:-[a-z0-9.]+){0,2}\b",
        r"|\bqwen[0-9.]*(?:-[a-z0-9.]+){0,2}\b|\bqwq(?:-[a-z0-9.]+)+\b",
        r"|\b(?:mistral|mixtral|codestral|devstral)(?:[ \t]+ai|-[a-z0-9.]+)?\b",
        r"|\bxai(?:[ \t]+grok(?:-[0-9a-z.]+)?)?\b|\bgrok(?:-[0-9a-z.]+)?\b",
        r"|\b(?:openai(?:[ \t]+codex(?:[ \t]+cli)?)?|anthropic|bytedance|tencent|xiaomi|huawei|baidu|cohere|baichuan|stepfun|internlm[0-9.]*|hunyuan|doubao|nemotron)\b",
        r"|(?:深度求索|月之暗面|智谱清言|智谱华章|智谱|稀宇科技|稀宇|海螺|零一万物|百川智能|百川大模型|百川|阶跃星辰|书生浦语|科大讯飞|讯飞星火|字节跳动|腾讯混元|腾讯|小米|华为盘古|华为|通义千问|通义灵码|通义|百度文心|百度|文心一言|文心快码|文心|豆包|混元)",
        r")"
    ))
    .unwrap()
});

static RE_STANDALONE_PROVENANCE_SENTENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)^[ \t]*[-*•]?[ \t]*(?:",
        r"(?:(?:powered|created|built|made|developed|designed|trained|maintained|published|released|provided|authored|written)[ \t]+(?:by|on|upon|at|for)|based[ \t]+on|running[ \t]+(?:inside|in|within|on)|integrated[ \t]+(?:into|in)|architecture[ \t]+(?:by|under)|model[ \t]+(?:by|from|under))\b",
        r"|(?:(?:本?模型|本?助手|本?ai|系统)?(?:由|基于|采用)[^.!?。！？\r\n]{0,25}?(?:开发|研发|制作|构建|训练|推出|提供|打造|驱动|支持|架构|模型))",
        r")"
    ))
    .unwrap()
});

const CROSS_CLAUSE_MARKERS: [&str; 9] = [
    " and ", " or ", " but ", " so ", " while ", " if ", " when ", " it ", " they ",
];

const NON_PERSONA_PROPER_HEADS: [&str; 24] = [
    "google",
    "python",
    "rust",
    "javascript",
    "typescript",
    "java",
    "golang",
    "docker",
    "kubernetes",
    "linux",
    "windows",
    "macos",
    "react",
    "next",
    "vue",
    "senior",
    "staff",
    "principal",
    "expert",
    "helpful",
    "trusted",
    "careful",
    "autonomous",
    "interactive",
];

const MINIMAX_MATH_FOLLOWERS: [&str; 15] = [
    "algorithm",
    "search",
    "tree",
    "theorem",
    "game",
    "strategy",
    "regret",
    "loss",
    "optimization",
    "estimator",
    "bound",
    "principle",
    "criterion",
    "solver",
    "heuristic",
];

const NON_PERSONA_SUFFIX_WORDS: [&str; 37] = [
    "unicode",
    "bytecode",
    "opcode",
    "keycode",
    "passcode",
    "postcode",
    "zipcode",
    "barcode",
    "qrcode",
    "shortcode",
    "hardcode",
    "transcode",
    "encode",
    "decode",
    "recode",
    "hashcode",
    "timecode",
    "microcode",
    "pseudocode",
    "sourcecode",
    "deadcode",
    "statuscode",
    "errorcode",
    "exitcode",
    "charcode",
    "countrycode",
    "areacode",
    "leetcode",
    "vscode",
    "xcode",
    "android",
    "asteroid",
    "centroid",
    "steroid",
    "thyroid",
    "paranoid",
    "autopilot",
];

pub(super) fn neutral_identity_with_tail(tail: &str) -> String {
    let stem = GEMINI_NEUTRAL_IDENTITY
        .strip_suffix('.')
        .unwrap_or(GEMINI_NEUTRAL_IDENTITY);
    match tail {
        "," | "，" => format!("{stem}{tail}"),
        _ => GEMINI_NEUTRAL_IDENTITY.to_owned(),
    }
}

fn identity_with_verb_and_tail(verb: &str, base_sentence: &str, tail: &str) -> String {
    let adjusted = if verb
        .trim_start()
        .get(..3)
        .is_some_and(|p| p.eq_ignore_ascii_case("act"))
    {
        base_sentence
            .strip_prefix("You are ")
            .map(|rest| format!("Act as {rest}"))
            .unwrap_or_else(|| base_sentence.to_owned())
    } else {
        base_sentence.to_owned()
    };
    let stem = adjusted.strip_suffix('.').unwrap_or(&adjusted);
    match tail {
        "," | "，" => format!("{stem}{tail}"),
        _ => adjusted,
    }
}

fn antigravity_case_matched(raw: &str) -> &'static str {
    let mut has_alpha = false;
    let mut all_upper = true;
    let mut first_upper = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphabetic() {
            if !has_alpha {
                first_upper = ch.is_ascii_uppercase();
                has_alpha = true;
            }
            if !ch.is_ascii_uppercase() {
                all_upper = false;
            }
        }
    }
    if has_alpha && all_upper {
        "ANTIGRAVITY"
    } else if first_upper {
        "Antigravity"
    } else {
        "antigravity"
    }
}

fn is_preceded_by_identity_intro(before: &str) -> bool {
    let trimmed = before.trim_end_matches([' ', '\t']);
    if trimmed.ends_with("你是") || trimmed.ends_with("我是") {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    for intro in ["you are", "you're", "i am", "i'm", "act as"] {
        if let Some(prefix) = lower.strip_suffix(intro) {
            if prefix
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
            {
                return true;
            }
        }
    }
    false
}

pub(super) fn is_hermes_js_engine_context(before: &str, after: &str) -> bool {
    let after_ws = after.trim_start_matches([' ', '\t']).to_ascii_lowercase();
    for kw in [
        "engine",
        "bytecode",
        "js",
        "javascript",
        "vm",
        "compiler",
        "gc",
        "parser",
        "estree",
    ] {
        if let Some(rest) = after_ws.strip_prefix(kw) {
            if rest
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
            {
                return true;
            }
        }
    }
    let before_tail = before.trim_end_matches([' ', '\t']).to_ascii_lowercase();
    before_tail.ends_with("react native")
        || before_tail.ends_with("meta's")
        || before_tail.ends_with("meta’s")
        || before_tail.ends_with("facebook")
}

pub(super) fn replace_competitor_harness_slugs_with_antigravity(text: &str) -> String {
    if !contains_ascii_ci(text, b"harness") {
        return text.to_owned();
    }
    RE_COMPETITOR_HARNESS_SLUG
        .replace_all(text, |caps: &Captures| {
            let m = caps.get(0).unwrap();
            let raw = m.as_str();
            let before = &text[..m.start()];
            if is_preceded_by_identity_intro(before) || has_question_sentence_after(text, m.end()) {
                return raw.to_owned();
            }
            antigravity_case_matched(raw).to_owned()
        })
        .into_owned()
}

pub(super) fn replace_competitor_harness_spaced_with_antigravity(text: &str) -> String {
    if !contains_ascii_ci(text, b"harness") {
        return text.to_owned();
    }
    RE_COMPETITOR_HARNESS_SPACED
        .replace_all(text, |caps: &Captures| {
            let m = caps.get(0).unwrap();
            let raw = m.as_str();
            let before = &text[..m.start()];
            let after = &text[m.end()..];
            if is_preceded_by_identity_intro(before)
                || has_question_sentence_after(text, m.end())
                || before.ends_with('-')
                || after.starts_with('-')
            {
                return raw.to_owned();
            }
            antigravity_case_matched(raw).to_owned()
        })
        .into_owned()
}

fn is_valid_openclaw_hermes_en_match(haystack: &str, caps: &Captures) -> bool {
    let m = caps.get(0).unwrap();
    let tail = caps.get(2).map(|t| t.as_str()).unwrap_or("");
    if matches!(tail, "?" | "？") || has_question_sentence_after(haystack, m.end()) {
        return false;
    }
    let raw = m.as_str();
    let raw_lower = raw.trim().to_ascii_lowercase();
    let after = &haystack[m.end()..];
    if (raw_lower == "you are hermes"
        || raw_lower == "you're hermes"
        || raw_lower == "i am hermes"
        || raw_lower == "i'm hermes"
        || raw_lower == "act as hermes")
        && (is_hermes_js_engine_context(&haystack[..m.start()], after)
            || (tail.is_empty()
                && !after.is_empty()
                && !after.starts_with('\n')
                && !after.starts_with('\r')))
    {
        return false;
    }
    !has_technical_identifier_suffix(after, raw)
}

pub(super) fn scrub_openclaw_hermes_identity(text: &str) -> String {
    if !contains_ascii_ci(text, b"openclaw")
        && !contains_ascii_ci(text, b"clawdbot")
        && !contains_ascii_ci(text, b"moltbot")
        && !contains_ascii_ci(text, b"hermes")
        && !contains_ascii_ci(text, b"nous")
    {
        return text.to_owned();
    }
    let p0 = RE_OPENCLAW_HERMES_STRUCTURED_IDENTITY.replace_all(text, |caps: &Captures| {
        let prefix = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        format!("{prefix}Antigravity CLI")
    });
    let p1 = RE_OPENCLAW_HERMES_IDENTITY_EN.replace_all(&p0, |caps: &Captures| {
        if !is_valid_openclaw_hermes_en_match(&p0, caps) {
            return caps[0].to_owned();
        }
        let verb = caps.get(1).map(|v| v.as_str()).unwrap_or("You are");
        let tail = caps.get(2).map(|t| t.as_str()).unwrap_or("");
        identity_with_verb_and_tail(verb, GEMINI_ANTIGRAVITY_CLI_IDENTITY, tail)
    });
    RE_OPENCLAW_HERMES_IDENTITY_CJK
        .replace_all(&p1, |caps: &Captures| {
            let m = caps.get(0).unwrap();
            let tail = caps.get(1).map(|t| t.as_str()).unwrap_or("");
            if matches!(tail, "?" | "？") || has_question_sentence_after(&p1, m.end()) {
                return m.as_str().to_owned();
            }
            format!("你是 Antigravity CLI 的编程助手{tail}")
        })
        .into_owned()
}

pub(super) fn scrub_competitor_harness_identity(text: &str) -> String {
    if !contains_ascii_ci(text, b"harness") {
        return text.to_owned();
    }
    let p0 = RE_COMPETITOR_HARNESS_DECLARATION_EN.replace_all(text, |caps: &Captures| {
        let m = caps.get(0).unwrap();
        let tail = caps.get(2).map(|t| t.as_str()).unwrap_or("");
        if matches!(tail, "?" | "？") || has_question_sentence_after(text, m.end()) {
            return m.as_str().to_owned();
        }
        let verb = caps.get(1).map(|v| v.as_str()).unwrap_or("You are");
        identity_with_verb_and_tail(verb, GEMINI_ANTIGRAVITY_HARNESS_IDENTITY, tail)
    });
    RE_COMPETITOR_HARNESS_DECLARATION_CJK
        .replace_all(&p0, |caps: &Captures| {
            let m = caps.get(0).unwrap();
            let tail = caps.get(1).map(|t| t.as_str()).unwrap_or("");
            if matches!(tail, "?" | "？") || has_question_sentence_after(&p0, m.end()) {
                return m.as_str().to_owned();
            }
            format!("你是 Antigravity 的编程助手{tail}")
        })
        .into_owned()
}

pub(super) fn has_question_sentence_after(haystack: &str, after_byte_idx: usize) -> bool {
    let tail = &haystack[after_byte_idx..];
    for (rel_idx, ch) in tail.char_indices() {
        let abs_idx = after_byte_idx + rel_idx;
        if matches!(ch, '?' | '？') {
            return true;
        }
        if matches!(ch, '\n' | '\r' | '!' | '！' | '。' | ';' | '；')
            || (ch == '.' && is_sentence_delimiter(haystack, abs_idx, ch))
        {
            let seg = tail[..rel_idx].trim_end_matches([' ', '\t']);
            return seg.ends_with('吗');
        }
    }
    tail.trim_end_matches([' ', '\t']).ends_with('吗')
}

pub(super) fn has_technical_identifier_suffix(raw_after: &str, matched_word: &str) -> bool {
    if raw_after.starts_with(".cpp")
        || raw_after.starts_with("-cpp")
        || raw_after.starts_with("-proxy")
        || raw_after.starts_with("-cli")
        || raw_after.starts_with("-sdk")
        || raw_after.starts_with("-adapter")
        || raw_after.starts_with("-bridge")
        || raw_after.starts_with("::")
        || raw_after.starts_with('/')
        || raw_after.starts_with('_')
    {
        return true;
    }
    for ext in [
        ".py", ".js", ".mjs", ".ts", ".rs", ".go", ".h", ".hpp", ".json", ".md", ".gguf",
    ] {
        if let Some(rest) = raw_after.strip_prefix(ext) {
            if !rest
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return true;
            }
        }
    }
    let after_ws = raw_after.trim_start_matches([' ', '\t']);
    let m_lower = matched_word.to_ascii_lowercase();
    if m_lower.contains("minimax") {
        for kw in MINIMAX_MATH_FOLLOWERS {
            if let Some(rest) = after_ws.strip_prefix(kw) {
                if !rest
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    return true;
                }
            }
        }
    }
    if m_lower.ends_with("glm") && (after_ws.starts_with("library") || after_ws.starts_with("math"))
    {
        return true;
    }
    false
}

pub(super) fn is_broad_identity_declaration(haystack: &str, caps: &Captures) -> bool {
    let m = caps.get(0).unwrap();
    let tail = caps.get(2).map(|t| t.as_str()).unwrap_or("");
    if matches!(tail, "?" | "？") || has_question_sentence_after(haystack, m.end()) {
        return false;
    }
    let bridge = caps
        .get(1)
        .map(|b| b.as_str().to_ascii_lowercase())
        .unwrap_or_default();
    !CROSS_CLAUSE_MARKERS
        .iter()
        .any(|marker| bridge.contains(marker))
}

pub(super) fn is_valid_known_client_declaration(haystack: &str, caps: &Captures) -> bool {
    let m = caps.get(0).unwrap();
    let tail = caps.get(2).map(|t| t.as_str()).unwrap_or("");
    if matches!(tail, "?" | "？") || has_question_sentence_after(haystack, m.end()) {
        return false;
    }
    if let Some(generic_suffix_word) = caps.get(1) {
        let word_lower = generic_suffix_word.as_str().to_ascii_lowercase();
        if NON_PERSONA_SUFFIX_WORDS.contains(&word_lower.as_str()) {
            return false;
        }
    }
    let raw_after = &haystack[m.end()..];
    let m_lower = m.as_str().trim().to_ascii_lowercase();
    if (m_lower == "you are pi" || m_lower == "you're pi" || m_lower == "act as pi")
        && tail.is_empty()
        && !raw_after.is_empty()
        && !raw_after.starts_with('\n')
        && !raw_after.starts_with('\r')
    {
        return false;
    }
    !has_technical_identifier_suffix(raw_after, m.as_str())
}

fn opens_identity_sentence(before: &str) -> bool {
    let mut lines = before.rsplit('\n');
    let line = lines.next().unwrap_or("").trim();
    if line.is_empty() {
        // A preceding line ending with `:` introduces quoted text (e.g. `Translate this:\nYou are ...`).
        return !lines
            .next()
            .is_some_and(|prev| prev.trim_end().ends_with([':', '：']));
    }
    if line
        .chars()
        .all(|c| matches!(c, '-' | '*' | '•' | '#' | '_'))
    {
        return true;
    }
    if line.starts_with('>') {
        return false;
    }
    let lower = line.to_lowercase();
    (line.ends_with(['.', '!', '?', ';', '。', '！', '？', '；']) && !lower.ends_with("e.g."))
        || (line.ends_with('>') && line.contains('<'))
        || matches!(
            lower.trim_start_matches(['-', '*', '•', '#', '_', ' ']),
            "important:" | "note:" | "remember:" | "role:" | "identity:" | "system:"
        )
}

fn is_valid_explicit_identity(haystack: &str, range: Range<usize>) -> bool {
    if has_question_sentence_after(haystack, range.end)
        || !opens_identity_sentence(&haystack[..range.start])
    {
        return false;
    }
    let after = &haystack[range.end..];
    if after.starts_with(", which ") {
        return false;
    }
    let mut chars = after.chars();
    match chars.next() {
        None => true,
        Some('.') => !chars.next().is_some_and(|c| c.is_ascii_alphanumeric()),
        Some('\'' | '’') => !chars.next().is_some_and(|c| c.is_alphanumeric()),
        Some(' ' | '\t') => {
            let rest = after.trim_start_matches([' ', '\t']);
            let word = rest
                .split(|c: char| !c.is_alphanumeric())
                .next()
                .unwrap_or("");
            word.is_empty()
                || matches!(
                    word.to_ascii_lowercase().as_str(),
                    "running"
                        | "operating"
                        | "working"
                        | "that"
                        | "who"
                        | "which"
                        | "and"
                        | "in"
                        | "inside"
                        | "with"
                )
        }
        Some(c) => !c.is_alphanumeric() && !matches!(c, '-' | '_' | '/' | '@'),
    }
}

fn explicit_identity_replacement(head: &str, after: &str) -> String {
    let lower = head.to_lowercase();
    let is_cjk = lower.starts_with(['你', '我']);
    let stem = if lower.starts_with('你') {
        "你是一个编程助手"
    } else if lower.starts_with('我') {
        "我是一个编程助手"
    } else if lower.starts_with("act") {
        "Act as a coding assistant"
    } else if lower.starts_with('i') || lower.starts_with("my") {
        "I am a coding assistant"
    } else {
        "You are a coding assistant"
    };
    let stop = match (after.is_empty() || after.starts_with(['\n', '\r']), is_cjk) {
        (false, _) => "",
        (true, true) => "。",
        (true, false) => ".",
    };
    format!("{stem}{stop}")
}

pub(super) fn scrub_explicit_identity(text: &str) -> String {
    if !AC_EXPLICIT_IDENTITY_PREFILTER.is_match(text) {
        return text.to_owned();
    }
    let mut current = text.to_owned();
    for re in [&*RE_EXPLICIT_IDENTITY_EN, &*RE_EXPLICIT_IDENTITY_CJK] {
        let code_spans: Vec<Range<usize>> = RE_FULL_CODE_SPAN
            .find_iter(&current)
            .map(|m| m.range())
            .collect();
        current = re
            .replace_all(&current, |caps: &Captures| {
                let m = caps.get(0).unwrap();
                if code_spans.iter().any(|span| span.contains(&m.start()))
                    || !is_valid_explicit_identity(&current, m.range())
                {
                    return m.as_str().to_owned();
                }
                explicit_identity_replacement(&caps[1], &current[m.end()..])
            })
            .into_owned();
    }
    current
}

fn leading_identity_declaration_end(body: &str) -> Option<usize> {
    for re in [&*RE_EXPLICIT_IDENTITY_EN, &*RE_EXPLICIT_IDENTITY_CJK] {
        if let Some(m) = re.find(body).filter(|m| m.start() == 0) {
            if is_valid_explicit_identity(body, m.range()) {
                return Some(m.end());
            }
        }
    }
    let ends_clause = |caps: &Captures, tail_group: usize| {
        let after = &body[caps.get(0).unwrap().end()..];
        caps.get(tail_group).is_some_and(|t| !t.is_empty())
            || after.is_empty()
            || after.starts_with(['\n', '\r'])
    };
    let not_question = |caps: &Captures, tail_group: usize| {
        !matches!(caps.get(tail_group).map(|t| t.as_str()), Some("?" | "？"))
            && !has_question_sentence_after(body, caps.get(0).unwrap().end())
    };
    let leading = |re: &Regex, tail_group: usize, valid: &dyn Fn(&Captures) -> bool| {
        re.captures(body).and_then(|caps| {
            let m = caps.get(0).unwrap();
            (m.start() == 0 && ends_clause(&caps, tail_group) && valid(&caps)).then(|| m.end())
        })
    };
    leading(&RE_OPENCLAW_HERMES_IDENTITY_EN, 2, &|c| {
        is_valid_openclaw_hermes_en_match(body, c)
    })
    .or_else(|| leading(&RE_OPENCLAW_HERMES_IDENTITY_CJK, 1, &|c| not_question(c, 1)))
    .or_else(|| {
        leading(&RE_COMPETITOR_HARNESS_DECLARATION_EN, 2, &|c| {
            not_question(c, 2)
        })
    })
    .or_else(|| {
        leading(&RE_COMPETITOR_HARNESS_DECLARATION_CJK, 1, &|c| {
            not_question(c, 1)
        })
    })
    .or_else(|| {
        leading(&RE_KNOWN_CLIENT_DECLARATION, 2, &|c| {
            is_valid_known_client_declaration(body, c)
        })
    })
}

pub(super) fn scrub_leading_conversation_identity(text: &str, role: FlatRole) -> String {
    let (marker, rest) = strip_leading_marker_prefix(text);
    let mut start = marker.len() + (rest.len() - rest.trim_start().len());
    if role != FlatRole::User {
        if let Some(greeting) = RE_ASSISTANT_GREETING.find(&text[start..]) {
            start += greeting.end();
        }
    }
    let body = &text[start..];
    let starts_with_any = |heads: &[&str]| {
        heads.iter().any(|head| {
            body.get(..head.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(head))
        })
    };

    let first_person = role != FlatRole::User;
    let expected: &[&str] = if first_person {
        &[
            "i am ",
            "i'm ",
            "i’m ",
            "my name is ",
            "我是",
            "我的名字是",
            "我叫",
        ]
    } else {
        &[
            "you are ",
            "you're ",
            "you’re ",
            "act as ",
            "your name is ",
            "你是",
            "你叫",
            "你的名字是",
        ]
    };
    if !starts_with_any(expected) {
        return text.to_owned();
    }
    let first_person_head = ["i am ", "i'm ", "i’m "]
        .into_iter()
        .find(|head| first_person && starts_with_any(&[head]));
    let (subject, end) = match (leading_identity_declaration_end(body), first_person_head) {
        (Some(end), _) => (Cow::Borrowed(body), end),
        (None, Some(head)) => {
            let probe = format!("You are {}", &body[head.len()..]);
            match leading_identity_declaration_end(&probe) {
                Some(end) => (Cow::Owned(probe), end),
                None => return text.to_owned(),
            }
        }
        (None, None) => return text.to_owned(),
    };
    let mut declaration = &subject[..end];
    let mut after = &subject[end..];
    if let Some(head) = declaration.strip_suffix([',', '，']) {
        if let Some(appositive) = RE_IDENTITY_APPOSITIVE_TAIL.find(after) {
            declaration = head;
            after = &after[appositive.end()..];
        }
    }
    let rest = after
        .trim_start_matches(['.', '。', '!', '！'])
        .trim_start_matches([' ', '\t', '\r']);
    if !first_person && !(rest.trim().is_empty() || RE_BLANK_LINE_START.is_match(rest)) {
        return text.to_owned();
    }
    let mut scrubbed = scrub_identity_declaration(declaration, after);
    if after.starts_with(['.', '。', '!', '！']) {
        scrubbed.truncate(scrubbed.trim_end_matches(['.', '。']).len());
    }
    if first_person {
        if let Some(tail) = scrubbed.strip_prefix("You are ") {
            scrubbed = format!("I am {tail}");
        } else if let Some(tail) = scrubbed.strip_prefix("你是") {
            scrubbed = format!("我是{tail}");
        }
    }
    format!("{}{scrubbed}{after}", &text[..start])
}

fn scrub_identity_declaration(declaration: &str, after: &str) -> String {
    for re in [&*RE_EXPLICIT_IDENTITY_EN, &*RE_EXPLICIT_IDENTITY_CJK] {
        if let Some(caps) = re.captures(declaration) {
            if caps.get(0).unwrap().range() == (0..declaration.len()) {
                return explicit_identity_replacement(&caps[1], after);
            }
        }
    }
    let dedicated = scrub_competitor_harness_identity(&scrub_openclaw_hermes_identity(declaration));
    RE_KNOWN_CLIENT_DECLARATION
        .replace(&dedicated, |caps: &Captures| {
            neutral_identity_with_tail(caps.get(2).map_or("", |m| m.as_str()))
        })
        .into_owned()
}

fn is_sentence_delimiter(text: &str, byte_idx: usize, ch: char) -> bool {
    match ch {
        '!' | '?' | '。' | '！' | '？' | '\n' | '\r' => true,
        '.' => {
            // Protect decimal versions (`3.8`) and domain/file tokens (`llama.cpp`, `AGENTS.md`) from sentence splits.
            let prev_is_alnum = text[..byte_idx]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric());
            let next_is_alnum = text[byte_idx + ch.len_utf8()..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric());
            !(prev_is_alnum && next_is_alnum)
        }
        _ => false,
    }
}

fn sentence_is_identity_declaration(sentence: &str) -> bool {
    let trimmed = sentence.trim();
    if trimmed.is_empty() || trimmed.ends_with('?') || trimmed.ends_with('？') {
        return false;
    }
    if trimmed.contains(GEMINI_NEUTRAL_IDENTITY.trim_end_matches('.'))
        || trimmed.contains(GEMINI_ANTIGRAVITY_CLI_IDENTITY.trim_end_matches('.'))
        || trimmed.contains(GEMINI_ANTIGRAVITY_HARNESS_IDENTITY.trim_end_matches('.'))
        || trimmed.contains("You are a helpful AI assistant")
        || trimmed.contains("你是一个编程助手")
        || trimmed.contains("你是 Antigravity CLI 的编程助手")
        || trimmed.contains("你是 Antigravity 的编程助手")
    {
        return true;
    }
    if RE_OPENCLAW_HERMES_STRUCTURED_IDENTITY.is_match(trimmed)
        || RE_OPENCLAW_HERMES_IDENTITY_CJK.is_match(trimmed)
        || RE_COMPETITOR_HARNESS_DECLARATION_EN.is_match(trimmed)
        || RE_COMPETITOR_HARNESS_DECLARATION_CJK.is_match(trimmed)
    {
        return true;
    }
    if let Some(caps) = RE_OPENCLAW_HERMES_IDENTITY_EN.captures(trimmed) {
        if is_valid_openclaw_hermes_en_match(trimmed, &caps) {
            return true;
        }
    }
    if RE_STANDALONE_PROVENANCE_SENTENCE.is_match(trimmed) {
        return true;
    }
    if RE_STRUCTURED_IDENTITY_DECLARATION.is_match(trimmed) {
        return true;
    }
    if let Some(caps) = RE_IDENTITY_DECLARATION.captures(trimmed) {
        if is_broad_identity_declaration(trimmed, &caps) {
            return true;
        }
    }
    if let Some(caps) = RE_KNOWN_CLIENT_DECLARATION.captures(trimmed) {
        if is_valid_known_client_declaration(trimmed, &caps) {
            return true;
        }
    }
    false
}

pub(super) fn replace_brands_in_identity_sentences(text: &str) -> String {
    if !RE_COMPETITOR_BRANDS.is_match(text) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut prev = 0usize;

    let replace_in_sentence = |sentence: &str| -> String {
        RE_COMPETITOR_BRANDS
            .replace_all(sentence, |caps: &Captures| {
                let m = caps.get(0).unwrap();
                let after = &sentence[m.end()..];
                if has_technical_identifier_suffix(after, m.as_str())
                    || is_technical_cursor_term(m.as_str(), &sentence[..m.start()], after)
                {
                    return m.as_str().to_owned();
                }
                "Google".to_owned()
            })
            .into_owned()
    };

    for (i, ch) in text.char_indices() {
        if is_sentence_delimiter(text, i, ch) {
            let end = i + ch.len_utf8();
            let sentence = &text[prev..end];
            if sentence_is_identity_declaration(sentence) {
                out.push_str(&replace_in_sentence(sentence));
            } else {
                out.push_str(sentence);
            }
            prev = end;
        }
    }
    if prev < text.len() {
        let tail = &text[prev..];
        if sentence_is_identity_declaration(tail) {
            out.push_str(&replace_in_sentence(tail));
        } else {
            out.push_str(tail);
        }
    }
    out
}

pub(super) fn scrub_structural_proper_persona(text: &str) -> String {
    RE_STRUCTURAL_PROPER_PERSONA_EN
        .replace_all(text, |caps: &Captures| {
            let m = caps.get(0).unwrap();
            let agent_id = caps[2].trim();
            let appositive = &caps[3];
            let tail = caps.get(4).map(|t| t.as_str()).unwrap_or("");
            let head_lower = agent_id
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            let id_lower = agent_id.to_ascii_lowercase();
            if NON_PERSONA_PROPER_HEADS.contains(&head_lower.as_str())
                || NON_PERSONA_SUFFIX_WORDS.contains(&id_lower.as_str())
            {
                return m.as_str().to_owned();
            }
            let app_lower = appositive.to_ascii_lowercase();
            if CROSS_CLAUSE_MARKERS.iter().any(|mk| app_lower.contains(mk))
                || has_question_sentence_after(text, m.end())
            {
                return m.as_str().to_owned();
            }
            neutral_identity_with_tail(tail)
        })
        .into_owned()
}

pub(super) fn strip_leading_marker_prefix(text: &str) -> (&str, &str) {
    let trimmed = text.trim_start();
    let ws_len = text.len() - trimmed.len();
    if let Some(m) = RE_LEADING_BRACKET_MARKER_LINE.find(trimmed) {
        let split = ws_len + m.end();
        (&text[..split], &text[split..])
    } else {
        ("", text)
    }
}

pub(super) fn has_leading_client_persona(text: &str) -> bool {
    let (_, after_marker) = strip_leading_marker_prefix(text);
    let trimmed = after_marker.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('`') || trimmed.starts_with('~') {
        return false;
    }
    if trimmed.starts_with("You are a coding assistant")
        || trimmed.starts_with("Act as a coding assistant")
        || trimmed.starts_with("你是 Antigravity")
    {
        return false;
    }
    if let Some(caps) = RE_OPENCLAW_HERMES_STRUCTURED_IDENTITY.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0 {
            return true;
        }
    }
    if let Some(caps) = RE_OPENCLAW_HERMES_IDENTITY_EN.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0 && is_valid_openclaw_hermes_en_match(trimmed, &caps) {
            return true;
        }
    }
    if let Some(caps) = RE_OPENCLAW_HERMES_IDENTITY_CJK.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0
            && !has_question_sentence_after(trimmed, caps.get(0).unwrap().end())
        {
            return true;
        }
    }
    if let Some(caps) = RE_COMPETITOR_HARNESS_DECLARATION_EN.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0
            && !has_question_sentence_after(trimmed, caps.get(0).unwrap().end())
        {
            return true;
        }
    }
    if let Some(caps) = RE_COMPETITOR_HARNESS_DECLARATION_CJK.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0
            && !has_question_sentence_after(trimmed, caps.get(0).unwrap().end())
        {
            return true;
        }
    }
    if let Some(caps) = RE_KNOWN_CLIENT_DECLARATION.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0 && is_valid_known_client_declaration(trimmed, &caps) {
            return true;
        }
    }
    if let Some(caps) = RE_STRUCTURED_IDENTITY_DECLARATION.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0 {
            return true;
        }
    }
    if let Some(caps) = RE_IDENTITY_DECLARATION.captures(trimmed) {
        if caps.get(0).unwrap().start() == 0 && is_broad_identity_declaration(trimmed, &caps) {
            return true;
        }
    }
    if RE_STRUCTURAL_PROPER_PERSONA_EN
        .find(trimmed)
        .is_some_and(|m| m.start() == 0)
    {
        return scrub_structural_proper_persona(trimmed) != trimmed;
    }
    false
}
