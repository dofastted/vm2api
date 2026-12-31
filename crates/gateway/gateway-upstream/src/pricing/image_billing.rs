use super::*;
use gateway_ir::{ImageModelSpec, ImageProvider};
use gateway_store::{ApiKeyAuthRecord, ImageBilling};

const SCALE: i128 = 100_000_000;

pub(super) fn positive_price(value: f64) -> Option<i64> {
    let scaled = (value * SCALE as f64).round();
    (scaled >= 1.0 && scaled <= (1_u64 << 53) as f64 && scaled / SCALE as f64 == value)
        .then_some(scaled as i64)
}

pub(super) fn image_price(
    compiled: &CompiledCatalog,
    platform: PricingPlatform,
    id: &str,
    at: i64,
) -> Option<ResolvedModelPrice> {
    let name = platform.as_str();
    for key in [
        format!("{name}/{id}"),
        format!("{name}/*"),
        format!("*/{id}"),
    ] {
        if compiled.raw.overrides_raw.contains_key(&key) {
            let ov = compiled.overrides_by_target[platform.index()].get(&key)?;
            return Some(ResolvedModelPrice {
                id: id.into(),
                platform,
                price: ov.price.clone(),
                source: "override".into(),
                version: ov.updated_at.clone(),
            });
        }
    }
    if let Some(price) = compiled
        .models_dev
        .get(platform, id)
        .and_then(|m| m.price.as_ref())
        .filter(|p| p.image.is_some())
    {
        return Some(ResolvedModelPrice {
            id: id.into(),
            platform,
            price: price.clone(),
            source: "models.dev".into(),
            version: compiled.models_dev.fetched_at.clone(),
        });
    }
    Some(ResolvedModelPrice {
        id: id.into(),
        platform,
        price: builtin_rate(platform, id, at)?,
        source: BUILTIN_PRICE_SOURCE.into(),
        version: Some(BUILTIN_PRICE_VERSION.into()),
    })
}

#[derive(Clone, Debug, Serialize)]
pub struct ImageBillingQuote {
    pub mode: &'static str,
    pub model: &'static str,
    pub requested_n: u32,
    pub unit_price_usd: Option<f64>,
    pub price_source: String,
    pub price_version: Option<String>,
    pub rate_multiplier: f64,
    pub rates: Option<ModelPriceSpec>,
    #[serde(skip)]
    google: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImageAmount {
    /// Integer multiples of 10^-8 USD.
    pub base: i64,
    pub actual: i64,
    pub units: u32,
    pub requests: u32,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct ImageTokens {
    pub input: u64,
    pub image_input: Option<u64>,
    pub cached: u64,
    pub cached_image: Option<u64>,
    pub output: u64,
    pub image_output: u64,
    pub thoughts: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub image_usage_incomplete: bool,
}

fn modality(details: &Value, total: u64) -> Option<u64> {
    let mut image = None;
    let mut text = None;
    for entry in details.as_array()? {
        let slot = match entry["modality"].as_str()? {
            "IMAGE" => &mut image,
            "TEXT" => &mut text,
            _ => return None,
        };
        if slot.replace(entry["tokenCount"].as_u64()?).is_some() {
            return None;
        }
    }
    let image = image.unwrap_or(0);
    (image.checked_add(text.unwrap_or(0))? == total).then_some(image)
}

impl ImageTokens {
    pub fn google(u: &Value) -> Option<Self> {
        let input = u["promptTokenCount"].as_u64()?;
        let candidates = u["candidatesTokenCount"].as_u64()?;
        let thoughts = match u.get("thoughtsTokenCount") {
            Some(v) => v.as_u64()?,
            None => u["totalTokenCount"]
                .as_u64()?
                .checked_sub(input.checked_add(candidates)?)?,
        };
        let output = candidates.checked_add(thoughts)?;
        let total = input.checked_add(output)?;
        if total > i64::MAX as u64
            || u.get("totalTokenCount")
                .is_some_and(|v| v.as_u64() != Some(total))
        {
            return None;
        }
        let cached = match u.get("cachedContentTokenCount") {
            None => 0,
            Some(v) => v.as_u64()?,
        };
        if cached > input {
            return None;
        }
        let image_output = modality(&u["candidatesTokensDetails"], candidates)?;
        let image_input = match u.get("promptTokensDetails") {
            Some(d) => Some(modality(d, input)?),
            None => None,
        };
        let cached_image = match u.get("cacheTokensDetails") {
            Some(d) => Some(modality(d, cached)?),
            None if cached == 0 => Some(0),
            None => None,
        };
        if let (Some(images), Some(cached_images)) = (image_input, cached_image)
            && (cached_images > images || cached - cached_images > input - images)
        {
            return None;
        }
        Some(Self {
            input,
            image_input,
            cached,
            cached_image,
            output,
            image_output,
            thoughts,
            image_usage_incomplete: false,
        })
    }

    pub fn openai(u: &Value) -> Option<Self> {
        let usage = ImageUsageInput::from_usage_json(u, None, true);
        let (_, image, _, cached_image) = usage.checked_inputs()?;
        Some(Self {
            input: usage.input_tokens,
            image_input: Some(image),
            cached: usage.cached_input_tokens?,
            cached_image: Some(cached_image),
            output: usage.output_tokens,
            image_output: usage.output_tokens,
            thoughts: 0,
            image_usage_incomplete: ImageUsageInput::cache_count_omitted(u),
        })
    }
}

impl PriceCatalog {
    pub fn has_custom_image_price(&self, model: &str, provider: ImageProvider) -> bool {
        if model.is_empty() || model.len() > 100 || model == "*" {
            return false;
        }
        let platform = match provider {
            ImageProvider::Openai => PricingPlatform::OpenAi,
            ImageProvider::Google => PricingPlatform::Google,
        };
        let id = model.to_ascii_lowercase();
        let compiled = self.compiled.load();
        compiled
            .pick_exact_override(platform, &id)
            .map(|entry| &entry.price)
            .or_else(|| compiled.models_dev.get(platform, &id)?.price.as_ref())
            .is_some_and(|price| price.image.is_some())
    }

    pub fn resolve_panel_price(&self, id: &str, at: i64) -> Option<ResolvedModelPrice> {
        if let Some(spec) = gateway_ir::resolve_image_model(id)
            && spec.provider == ImageProvider::Google
        {
            return image_price(
                &self.compiled.load(),
                PricingPlatform::Google,
                spec.pricing_id,
                at,
            );
        }
        self.resolve_price(id, at)
    }

    pub fn image_quote(
        &self,
        key: &ApiKeyAuthRecord,
        spec: &ImageModelSpec,
        n: u32,
        at: i64,
    ) -> Option<ImageBillingQuote> {
        self.quote_for_policy(key, key.image_billing.as_ref()?, spec, n, at)
    }

    pub fn standard_image_cost(
        &self,
        key: &ApiKeyAuthRecord,
        model: &str,
        usage: &Value,
        at: i64,
    ) -> Option<UnifiedCostBreakdown> {
        let spec = gateway_ir::resolve_image_model(model)?;
        let quote = self.quote_for_policy(key, &ImageBilling::Actual, spec, 1, at)?;
        let tokens = if quote.google
            && (usage.get("usageMetadata").is_some() || usage.get("promptTokenCount").is_some())
        {
            ImageTokens::google(usage.get("usageMetadata").unwrap_or(usage))?
        } else {
            ImageTokens::openai(usage)?
        };
        let amount = quote.settle(1, Some(tokens), false)?;
        let total_cost = amount.base as f64 / SCALE as f64;
        Some(UnifiedCostBreakdown {
            known: true,
            pricing_model: Some(spec.pricing_id.into()),
            price_source: Some(quote.price_source),
            price_version: quote.price_version,
            image_cost: Some(total_cost),
            total_cost,
            actual_cost: amount.actual as f64 / SCALE as f64,
            effective_rate_multiplier: quote.rate_multiplier,
            ..Default::default()
        })
    }

    fn quote_for_policy(
        &self,
        key: &ApiKeyAuthRecord,
        policy: &ImageBilling,
        spec: &ImageModelSpec,
        n: u32,
        at: i64,
    ) -> Option<ImageBillingQuote> {
        if !(1..=4).contains(&n) {
            return None;
        }
        let google = spec.provider == ImageProvider::Google;
        let platform = if google {
            PricingPlatform::Google
        } else {
            PricingPlatform::OpenAi
        };
        let mut quote = ImageBillingQuote {
            mode: "actual",
            model: spec.id,
            requested_n: n,
            unit_price_usd: None,
            price_source: String::new(),
            price_version: None,
            rate_multiplier: key.rate_multiplier,
            rates: None,
            google,
        };
        let resolve = || image_price(&self.compiled.load(), platform, spec.pricing_id, at);
        match policy {
            ImageBilling::Actual => {
                let p = resolve()?;
                let image = p.price.image?;
                positive_price(p.price.input)?;
                positive_price(image.input)?;
                positive_price(image.output)?;
                if google {
                    positive_price(p.price.output)?;
                }
                quote.price_source = p.source;
                quote.price_version = p.version;
                quote.rates = Some(p.price);
            }
            ImageBilling::PerImage {
                unit_price_usd,
                model_prices_usd,
            }
            | ImageBilling::PerRequest {
                unit_price_usd,
                model_prices_usd,
            } => {
                let by_image = matches!(policy, ImageBilling::PerImage { .. });
                quote.mode = if by_image { "per_image" } else { "per_request" };
                let model_price = model_prices_usd.get(spec.id).copied();
                if let Some(unit) = model_price.or(*unit_price_usd) {
                    quote.price_source = if model_price.is_some() {
                        "key_model"
                    } else {
                        "key_default"
                    }
                    .into();
                    quote.price_version = Some(format!("{}:{unit:.8}", key.id));
                    quote.unit_price_usd = Some(unit);
                    quote.rate_multiplier = 1.0;
                } else {
                    let p = resolve()?;
                    let rates = p.price.per_call?;
                    quote.unit_price_usd = if by_image {
                        rates.image_output
                    } else {
                        rates.image_request
                    };
                    quote.price_source = "catalog".into();
                    quote.price_version = p.version;
                }
                quote.settle(1, None, false)?;
                quote.settle(n, None, false)?;
            }
        }
        positive_price(quote.rate_multiplier)?;
        Some(quote)
    }
}

impl ImageBillingQuote {
    pub fn usage(&self, payload: &Value) -> Option<ImageTokens> {
        if self.google {
            ImageTokens::google(
                payload
                    .get("usageMetadata")
                    .or_else(|| payload["usage"].get("usageMetadata"))
                    .unwrap_or(&payload["usage"]),
            )
        } else {
            ImageTokens::openai(&payload["usage"])
        }
    }

    fn actual_base(&self, u: ImageTokens) -> Option<i64> {
        let p = self.rates.as_ref()?;
        let image = p.image?;
        if u.cached > 0 && self.google && self.price_source != "override" {
            return None;
        }
        let (img, cached_img) =
            if p.input == image.input && (u.cached == 0 || p.cache_read == image.cache_read) {
                (0, 0)
            } else {
                (u.image_input?, u.cached_image?)
            };
        let cached_text = u.cached.checked_sub(cached_img)?;
        let mut sum = 0_i128;
        for (tokens, rate) in [
            (u.input.checked_sub(img)?.checked_sub(cached_text)?, p.input),
            (cached_text, p.cache_read),
            (img.checked_sub(cached_img)?, image.input),
            (cached_img, image.cache_read),
            (u.output.checked_sub(u.image_output)?, p.output),
            (u.image_output, image.output),
        ] {
            if tokens > 0 {
                sum = sum.checked_add(i128::from(tokens) * i128::from(positive_price(rate)?))?;
            }
        }
        i64::try_from(sum.checked_add(500_000)? / 1_000_000).ok()
    }

    /// Only confirmed writes count; failures bill only at fixed price and only after a confirmed image.
    pub fn settle(
        &self,
        delivered: u32,
        usage: Option<ImageTokens>,
        cancelled: bool,
    ) -> Option<ImageAmount> {
        if delivered > self.requested_n {
            return None;
        }
        if delivered == 0 && !(cancelled && self.rates.is_some() && usage.is_some()) {
            return Some(ImageAmount::default());
        }
        let requests = u32::from(delivered > 0);
        let units = if self.mode == "per_image" {
            delivered
        } else {
            requests
        };
        let base = if self.rates.is_some() {
            let u = usage?;
            if delivered > 0 && u.image_output == 0 {
                return None;
            }
            self.actual_base(u)?
        } else {
            positive_price(self.unit_price_usd?)?.checked_mul(i64::from(units))?
        };
        let product = i128::from(base) * i128::from(positive_price(self.rate_multiplier)?);
        let actual = i64::try_from((product + SCALE / 2) / SCALE).ok()?;
        (base > 0 && actual > 0 && actual <= 1_i64 << 53 && base <= 1_i64 << 53).then_some(
            ImageAmount {
                base,
                actual,
                units,
                requests,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn quote(id: &str, billing: Value) -> ImageBillingQuote {
        let cat = PriceCatalog::new();
        cat.update_from_settings_json(Some(&json!({"openai/gpt-image-2":{
            "input":5,"output":0,"cache_read":1.25,"per_call":{"image_output":0.03,"image_request":0.05,"web_search":0.01}
        }})),None);
        let key = ApiKeyAuthRecord {
            image_billing: Some(serde_json::from_value(billing).unwrap()),
            rate_multiplier: 1.2,
            ..Default::default()
        };
        cat.image_quote(&key, gateway_ir::resolve_image_model(id).unwrap(), 4, 0)
            .unwrap()
    }

    #[test]
    fn fixed_image_prices_are_final_only_for_key_overrides() {
        for (mode, catalog) in [("per_image", 3_600_000), ("per_request", 6_000_000)] {
            let mut policy = json!({"mode":mode});
            for (source, expected) in [
                ("catalog", catalog),
                ("key_default", 4_000_000),
                ("key_model", 8_000_000),
            ] {
                let q = quote("gpt-image-2", policy.clone());
                assert_eq!(q.price_source, source);
                assert_eq!(
                    q.rate_multiplier,
                    if source == "catalog" { 1.2 } else { 1.0 }
                );
                for d in [0, 2, 4] {
                    for cancel in [true, false] {
                        let amount = q.settle(d, None, cancel).unwrap();
                        let units = if mode == "per_image" { d } else { d.min(1) };
                        assert_eq!(amount.actual, expected * i64::from(units));
                        assert_eq!(amount.requests, d.min(1));
                        if source != "catalog" {
                            assert_eq!(amount.base, amount.actual);
                        }
                    }
                }
                if source == "catalog" {
                    policy["unit_price_usd"] = json!(0.04);
                } else {
                    policy["model_prices_usd"] = json!({"gpt-image-2":0.08});
                }
            }
        }
        for v in [0., -1., 0.000000001, 1e30, f64::INFINITY] {
            assert!(positive_price(v).is_none());
        }
    }

    #[test]
    fn omitted_image_cache_bills_full_inputs_without_claiming_a_reported_zero() {
        let mut usage = json!({"input_tokens":100,"output_tokens":200,"input_tokens_details":{"text_tokens":50,"image_tokens":50}});
        let quote = quote("gpt-image-2.6-flare", json!({"mode":"actual"}));
        for missing in [true, false] {
            let tokens = ImageTokens::openai(&usage).unwrap();
            assert_eq!(quote.settle(2, Some(tokens), false).unwrap().base, 665000);
            assert_eq!(
                json!(tokens)
                    .get("image_usage_incomplete")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                missing
            );
            usage["cached_tokens"] = json!(0);
        }
    }

    #[test]
    fn official_image_cache_split_is_shared_by_tools_edits_and_multi_output_settlement() {
        let cat = PriceCatalog::new();
        for id in [
            "gpt-image-2.6-flare",
            "gpt-image-2.6-sunburst",
            "gpt-image-2.5-flare",
            "gpt-image-2.5-sunburst",
        ] {
            let mut u = json!({"input_tokens":100,"output_tokens":200,"input_tokens_details":{"text_tokens":40,"image_tokens":60},"cached_tokens":30,"cached_tokens_details":{"cached_text_tokens":10,"cached_image_tokens":20}});
            let q = quote(id, json!({"mode":"actual"}));
            let tokens = ImageTokens::openai(&u).unwrap();
            for (n, cancel) in [(1, false), (4, false), (2, true), (0, true)] {
                let a = q.settle(n, Some(tokens), cancel).unwrap();
                assert_eq!((a.base, a.actual), (652250, 782700));
            }
            let tool = |value: &Value| {
                cat.image_cost_from_usage(
                    &ImageUsageInput::from_usage_json(value, Some(id.into()), false),
                    0,
                )
            };
            assert_eq!(tool(&u).image_cost, Some(0.0065225));
            u["cached_tokens_details"]["cached_text_tokens"] = json!(11);
            assert!(!tool(&u).known && ImageTokens::openai(&u).is_none());
            u.as_object_mut().unwrap().remove("cached_tokens_details");
            assert!(!tool(&u).known && ImageTokens::openai(&u).is_none());
            u["input_tokens_details"] = json!({"text_tokens":100,"image_tokens":0});
            assert_eq!(tool(&u).image_cost, Some(0.0063875));
        }
    }

    #[test]
    fn image_actual_requires_verified_modalities_and_cancel_never_counts_an_attempt() {
        let mut u = json!({"input_tokens":100,"output_tokens":200,"input_tokens_details":{"text_tokens":50,"image_tokens":50,"cached_tokens":100},"output_tokens_details":{"image_tokens":200}});
        for id in ["gpt-image-2.6-flare", "gpt-image-2.6-sunburst"] {
            let q = quote(id, json!({"mode":"actual"}));
            let tokens = ImageTokens::openai(&u);
            let success = q.settle(1, tokens, false).unwrap();
            assert_eq!((success.base, success.actual), (616250, 739500));
            assert_eq!(q.settle(0, tokens, true).unwrap().requests, 0);
            assert_eq!(q.settle(0, tokens, true).unwrap().actual, 739500);
            assert_eq!(q.settle(0, tokens, false).unwrap().actual, 0);
            assert!(q.settle(1, None, false).is_none());
        }
        u["input_tokens_details"]["cached_tokens"] = json!(11);
        assert!(ImageTokens::openai(&u).is_none());
        u["input_tokens_details"]["cached_tokens_details"] =
            json!({"text_tokens":6,"image_tokens":5});
        assert_eq!(ImageTokens::openai(&u).unwrap().cached_image, Some(5));
        u["input_tokens_details"]["cached_tokens_details"]["text_tokens"] = json!(7);
        assert!(ImageTokens::openai(&u).is_none());
        for (id, expected) in [
            ("gemini-3.1-flash-image", 7685100),
            ("gemini-nano-banana-3", 3853800),
        ] {
            let q = quote(id, json!({"mode":"actual"}));
            let mut u = json!({"promptTokenCount":42,"totalTokenCount":1332,"candidatesTokenCount":1280,"thoughtsTokenCount":10,"candidatesTokensDetails":[{"modality":"IMAGE","tokenCount":1280}]});
            let amount = |v: &Value| q.settle(1, ImageTokens::google(v), false);
            assert_eq!(amount(&u).unwrap().base, expected);
            assert_eq!(amount(&u).unwrap().actual, expected * 12 / 10);
            let key = ApiKeyAuthRecord {
                rate_multiplier: 1.2,
                ..Default::default()
            };
            let catalog = PriceCatalog::new();
            let standard = catalog.standard_image_cost(&key, id, &u, 0).unwrap();
            assert_eq!(
                standard.actual_cost,
                amount(&u).unwrap().actual as f64 / 1e8
            );
            u["thoughtsTokenCount"] = json!(20);
            assert!(amount(&u).is_none());
            assert!(catalog.standard_image_cost(&key, id, &u, 0).is_none());
            u["candidatesTokenCount"] = json!(1270);
            u["candidatesTokensDetails"][0]["tokenCount"] = json!(1270);
            assert_ne!(amount(&u).unwrap().base, expected);
            u["cachedContentTokenCount"] = json!(1);
            assert!(amount(&u).is_none());
            assert!(
                amount(&json!({"input_tokens":42,"output_tokens":1290,"total_tokens":1332}))
                    .is_none()
            );
        }
    }
}
