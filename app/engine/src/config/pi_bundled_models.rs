//! The model list shipped for one provider (`src/lib/piBundledModels.ts`): the
//! fallback when the provider's own `/models` cannot be read (no list
//! endpoint, an unverifiable key, an outage). Without it the app's model
//! picker stays empty and the contact cannot be saved.
//!
//! TypeScript reads these rows out of the `pi-ai` package at run time. The
//! Rust engine has no such package, so `pi_bundled_models.txt` is a snapshot
//! of `@earendil-works/pi-ai` 1.10.0 (MIT) for the providers in
//! `PI_PROVIDER_CATALOG`: `@provider` opens a section, then one model per line
//! marked `+` (accepts images) or `-` (text only), in the package's order.

use super::pi_models::PiModel;

const BUNDLED: &str = include_str!("pi_bundled_models.txt");

/// `bundledProviderModels(providerId)`; `[]` for a provider without a section.
pub fn bundled_provider_models(provider_id: &str) -> Vec<PiModel> {
    BUNDLED
        .lines()
        .skip_while(|line| line.strip_prefix('@') != Some(provider_id))
        .skip(1)
        .take_while(|line| !line.starts_with('@'))
        .filter_map(|line| {
            let supports_images = line.starts_with('+');
            let model = line.strip_prefix(['+', '-'])?;
            Some(PiModel {
                provider: provider_id.to_string(),
                model: model.to_string(),
                supports_images,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::pi_custom_provider::is_custom_provider;
    use crate::config::pi_models::PI_PROVIDER_CATALOG;

    #[test]
    fn every_catalogue_provider_has_models_except_the_bring_your_own_ones() {
        for provider in PI_PROVIDER_CATALOG {
            let models = bundled_provider_models(provider.id);
            assert_eq!(
                models.is_empty(),
                is_custom_provider(Some(provider.id)),
                "{}",
                provider.id
            );
            assert!(models
                .iter()
                .all(|m| m.provider == provider.id && !m.model.is_empty()));
        }
        assert!(bundled_provider_models("nope").is_empty());
        assert!(bundled_provider_models("").is_empty());
    }

    #[test]
    fn a_section_stops_at_the_next_provider_and_keeps_the_image_flag() {
        let models = bundled_provider_models("deepseek");
        assert_eq!(models.len(), 2);
        assert!(models.iter().all(|m| m.model.starts_with("deepseek")));
        assert!(bundled_provider_models("anthropic")
            .iter()
            .all(|m| m.supports_images));
        // Ids that themselves start with `@` are models, not sections.
        assert!(bundled_provider_models("cloudflare-workers-ai")
            .iter()
            .all(|m| m.model.starts_with("@cf/")));
    }
}
