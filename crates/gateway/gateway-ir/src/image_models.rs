//! Exact identities for image-only authorization. Legacy routing accepts wider spellings.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageProvider {
    Openai,
    Google,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageAdapter {
    CodexImages,
    GeminiImages,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageOperation {
    Generations,
    Edits,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageModelSpec {
    pub id: &'static str,
    pub display_name: &'static str,
    pub provider: ImageProvider,
    pub aliases: &'static [&'static str],
    pub snapshots: &'static [&'static str],
    pub operations: &'static [ImageOperation],
    pub adapter: ImageAdapter,
    pub pricing_id: &'static str,
    pub sort: i64,
    pub max_n: u8,
    pub supports_stream: bool,
    pub upstream_default: bool,
}

const fn codex(
    id: &'static str,
    display_name: &'static str,
    snapshots: &'static [&'static str],
    sort: i64,
    upstream_default: bool,
) -> ImageModelSpec {
    ImageModelSpec {
        id,
        display_name,
        snapshots,
        sort,
        upstream_default,
        provider: ImageProvider::Openai,
        aliases: &[],
        operations: &[ImageOperation::Generations, ImageOperation::Edits],
        adapter: ImageAdapter::CodexImages,
        pricing_id: id,
        max_n: 4,
        supports_stream: true,
    }
}

const fn gemini(
    id: &'static str,
    display_name: &'static str,
    aliases: &'static [&'static str],
    sort: i64,
) -> ImageModelSpec {
    ImageModelSpec {
        id,
        display_name,
        aliases,
        sort,
        provider: ImageProvider::Google,
        snapshots: &[],
        operations: &[ImageOperation::Generations, ImageOperation::Edits],
        adapter: ImageAdapter::GeminiImages,
        pricing_id: id,
        max_n: 4,
        supports_stream: false,
        upstream_default: false,
    }
}

pub const IMAGE_MODELS: &[ImageModelSpec] = &[
    codex("gpt-image-2.6-flare", "GPT Image 2.6 Flare", &[], 10, true),
    codex(
        "gpt-image-2.6-sunburst",
        "GPT Image 2.6 Sunburst",
        &[],
        20,
        false,
    ),
    codex(
        "gpt-image-2.5-flare",
        "GPT Image 2.5 Flare",
        &["gpt-image-2.5-flare-2026-09-08"],
        30,
        false,
    ),
    codex(
        "gpt-image-2.5-sunburst",
        "GPT Image 2.5 Sunburst",
        &["gpt-image-2.5-sunburst-2026-09-08"],
        40,
        false,
    ),
    codex(
        "gpt-image-2",
        "GPT Image 2",
        &["gpt-image-2-2026-04-21"],
        50,
        false,
    ),
    gemini(
        "gemini-3.1-flash-image",
        "Nano Banana 2",
        &["nano-banana-2"],
        30,
    ),
    gemini(
        "gemini-nano-banana-3",
        "Nano Banana 3",
        &["nano-banana-3"],
        31,
    ),
];

pub fn resolve_image_model(raw: &str) -> Option<&'static ImageModelSpec> {
    let raw = raw.trim_matches(' ');
    if raw.len() > 100 + "models/".len() {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    let id = lower.strip_prefix("models/").unwrap_or(&lower);
    if id.len() > 100
        || !id.as_bytes().first()?.is_ascii_alphanumeric()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return None;
    }
    IMAGE_MODELS
        .iter()
        .find(|m| m.id == id || m.aliases.contains(&id) || m.snapshots.contains(&id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_identities_are_unique_and_round_trip() {
        let mut names = std::collections::HashSet::new();
        assert_eq!(IMAGE_MODELS.len(), 7);
        for spec in IMAGE_MODELS {
            assert_eq!(
                crate::IMAGE_TOOL_MODELS.contains(spec),
                spec.provider == ImageProvider::Openai
            );
            for name in std::iter::once(&spec.id)
                .chain(spec.aliases)
                .chain(spec.snapshots)
            {
                assert!(names.insert(name));
                assert_eq!(resolve_image_model(name), Some(spec));
                assert_eq!(
                    resolve_image_model(&format!(" MODELS/{} ", name.to_ascii_uppercase())),
                    Some(spec)
                );
            }
        }
        assert_eq!(names.len(), 12);
        assert_eq!(
            resolve_image_model("nano-banana-3").unwrap().id,
            "gemini-nano-banana-3"
        );
    }

    #[test]
    fn refuses_ambiguous_or_unregistered_names() {
        for raw in [
            "",
            "  ",
            "models/",
            "models/models/gpt-image-2",
            "models/ gpt-image-2",
            "gpt-image-2\t",
            "\ngpt-image-2",
            "gpt-image-2\0",
            "gpt image-2",
            "a/gpt-image-2",
            "models%2Fgpt-image-2",
            "gpt-image-2/",
            "gpt-image-2[1m]",
            "gpt-image-2*",
            "*",
            "gpt-image-2-2026-04-20",
            "gрt-image-2",
            "gpt-image-2.6",
        ] {
            assert_eq!(resolve_image_model(raw), None, "{raw:?}");
        }
    }
}
