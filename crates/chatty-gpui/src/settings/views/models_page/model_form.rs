//! The rules of the Edit Model form, apart from the window.
//!
//! The Save button reads each field's text into a [`ModelForm`] and calls
//! [`ModelForm::apply`]; what comes back is the model to store, or the one
//! sentence to show the person. A number that cannot be read is an error that
//! names the field — it is never dropped or replaced by a default.

use crate::settings::models::models_store::ModelConfig;
use crate::settings::models::providers_store::ProviderType;

const API_VERSION_KEY: &str = "api_version";

/// The text of every field of the dialog, and the provider chosen in its
/// select (`None` when the select shows nothing, e.g. the model's provider is
/// not connected).
#[derive(Clone, Debug, Default)]
pub(super) struct ModelForm {
    pub name: String,
    pub model_identifier: String,
    pub temperature: String,
    pub preamble: String,
    pub max_tokens: String,
    pub max_context_window: String,
    pub top_p: String,
    pub cost_input: String,
    pub cost_output: String,
    pub api_version: String,
    pub provider: Option<ProviderType>,
}

impl ModelForm {
    /// The stored model with this form applied. Everything the form does not
    /// edit comes from `stored`.
    pub(super) fn apply(&self, stored: &ModelConfig) -> Result<ModelConfig, String> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err("Model name is required".to_string());
        }
        let model_identifier = self.model_identifier.trim();
        if model_identifier.is_empty() {
            return Err("Model identifier is required".to_string());
        }

        let temperature = optional_decimal(
            &self.temperature,
            "Temperature",
            "a number from 0 to 2",
            |v| (0.0..=2.0).contains(&v),
        )?
        .unwrap_or(1.0);
        let max_tokens = optional_whole(&self.max_tokens, "Max Tokens")?;
        let max_context_window = optional_whole(&self.max_context_window, "Max Context Window")?;
        let top_p = optional_decimal(&self.top_p, "Top P", "a number from 0 to 1", |v| {
            (0.0..=1.0).contains(&v)
        })?;
        let cost_per_million_input_tokens = optional_decimal(
            &self.cost_input,
            "Cost Per Million Input Tokens",
            "a number, 0 or more",
            |v| v >= 0.0,
        )?;
        let cost_per_million_output_tokens = optional_decimal(
            &self.cost_output,
            "Cost Per Million Output Tokens",
            "a number, 0 or more",
            |v| v >= 0.0,
        )?;

        let provider_type = self
            .provider
            .clone()
            .unwrap_or_else(|| stored.provider_type.clone());

        // Keep the stored keys; only the API version is the form's to set.
        let mut extra_params = stored.extra_params.clone();
        let api_version = self.api_version.trim();
        if matches!(provider_type, ProviderType::AzureOpenAI) && !api_version.is_empty() {
            extra_params.insert(API_VERSION_KEY.to_string(), api_version.to_string());
        } else {
            extra_params.remove(API_VERSION_KEY);
        }

        Ok(ModelConfig {
            name: name.to_string(),
            provider_type,
            model_identifier: model_identifier.to_string(),
            temperature: temperature as f32,
            preamble: self.preamble.clone(),
            max_tokens,
            max_context_window,
            top_p: top_p.map(|v| v as f32),
            extra_params,
            cost_per_million_input_tokens,
            cost_per_million_output_tokens,
            ..stored.clone()
        })
    }
}

/// An optional decimal: empty is `None`; spaces around it are ignored; one
/// comma stands for the decimal point. Anything else that is not a finite
/// number inside `allowed` is an error naming the field.
fn optional_decimal(
    text: &str,
    field: &str,
    allowed: &str,
    allowed_range: impl Fn(f64) -> bool,
) -> Result<Option<f64>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let normalised = if text.matches(',').count() == 1 && !text.contains('.') {
        text.replace(',', ".")
    } else {
        text.to_string()
    };
    match normalised.parse::<f64>() {
        Ok(v) if v.is_finite() && allowed_range(v) => Ok(Some(v)),
        _ => Err(format!("{field} must be {allowed}")),
    }
}

/// An optional whole number above 0: `4096` only — no separators.
fn optional_whole(text: &str, field: &str) -> Result<Option<i32>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match text.parse::<i32>() {
        Ok(v) if v > 0 => Ok(Some(v)),
        _ => Err(format!("{field} must be a whole number above 0")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored() -> ModelConfig {
        ModelConfig::new(
            "id-1".to_string(),
            "Old".to_string(),
            ProviderType::OpenRouter,
            "vendor/model".to_string(),
        )
    }

    fn form() -> ModelForm {
        ModelForm {
            name: "New".to_string(),
            model_identifier: "vendor/model".to_string(),
            temperature: "1".to_string(),
            ..ModelForm::default()
        }
    }

    #[test]
    fn temperature_table() {
        let err = "Temperature must be a number from 0 to 2";
        for (text, want) in [
            ("", Ok(1.0)),
            ("0.7", Ok(0.7)),
            ("  0.7 ", Ok(0.7)),
            ("0,7", Ok(0.7)),
            ("0", Ok(0.0)),
            ("2", Ok(2.0)),
            ("warm", Err(err)),
            ("-0.1", Err(err)),
            ("2.1", Err(err)),
            ("1,000.5", Err(err)),
            ("NaN", Err(err)),
        ] {
            let mut f = form();
            f.temperature = text.to_string();
            let got = f.apply(&stored()).map(|m| m.temperature);
            assert_eq!(got, want.map(|v: f32| v).map_err(String::from), "{text:?}");
        }
    }

    #[test]
    fn top_p_table() {
        let err = "Top P must be a number from 0 to 1";
        for (text, want) in [
            ("", Ok(None)),
            ("0.9", Ok(Some(0.9))),
            (" 0.9  ", Ok(Some(0.9))),
            ("0,9", Ok(Some(0.9))),
            ("text", Err(err)),
            ("-0.1", Err(err)),
            ("1.1", Err(err)),
        ] {
            let mut f = form();
            f.top_p = text.to_string();
            let got = f.apply(&stored()).map(|m| m.top_p);
            assert_eq!(got, want.map_err(String::from), "{text:?}");
        }
    }

    fn whole_table(
        set: fn(&mut ModelForm, String),
        get: fn(&ModelConfig) -> Option<i32>,
        field: &str,
    ) {
        let err = format!("{field} must be a whole number above 0");
        for (text, want) in [
            ("", Ok(None)),
            ("4096", Ok(Some(4096))),
            (" 4096 ", Ok(Some(4096))),
            ("4,096", Err(err.clone())),
            ("4.096", Err(err.clone())),
            ("many", Err(err.clone())),
            ("0", Err(err.clone())),
            ("-5", Err(err.clone())),
            ("99999999999", Err(err.clone())),
        ] {
            let mut f = form();
            set(&mut f, text.to_string());
            let got = f.apply(&stored()).map(|m| get(&m));
            assert_eq!(got, want, "{field}: {text:?}");
        }
    }

    #[test]
    fn max_tokens_table() {
        whole_table(|f, v| f.max_tokens = v, |m| m.max_tokens, "Max Tokens");
    }

    #[test]
    fn max_context_window_table() {
        whole_table(
            |f, v| f.max_context_window = v,
            |m| m.max_context_window,
            "Max Context Window",
        );
    }

    fn price_table(
        set: fn(&mut ModelForm, String),
        get: fn(&ModelConfig) -> Option<f64>,
        field: &str,
    ) {
        let err = format!("{field} must be a number, 0 or more");
        for (text, want) in [
            ("", Ok(None)),
            ("2.5", Ok(Some(2.5))),
            ("  2.5 ", Ok(Some(2.5))),
            ("2,50", Ok(Some(2.5))),
            ("0", Ok(Some(0.0))),
            ("cheap", Err(err.clone())),
            ("-1", Err(err.clone())),
            ("inf", Err(err.clone())),
        ] {
            let mut f = form();
            set(&mut f, text.to_string());
            let got = f.apply(&stored()).map(|m| get(&m));
            assert_eq!(got, want, "{field}: {text:?}");
        }
    }

    #[test]
    fn input_price_table() {
        price_table(
            |f, v| f.cost_input = v,
            |m| m.cost_per_million_input_tokens,
            "Cost Per Million Input Tokens",
        );
    }

    #[test]
    fn output_price_table() {
        price_table(
            |f, v| f.cost_output = v,
            |m| m.cost_per_million_output_tokens,
            "Cost Per Million Output Tokens",
        );
    }

    #[test]
    fn no_provider_chosen_keeps_the_stored_azure_model() {
        let mut azure = stored();
        azure.provider_type = ProviderType::AzureOpenAI;
        azure
            .extra_params
            .insert("api_version".to_string(), "2024-06-01".to_string());
        let mut f = form();
        f.api_version = "2024-06-01".to_string();
        let got = f.apply(&azure).unwrap();
        assert_eq!(got.provider_type, ProviderType::AzureOpenAI);
        assert_eq!(got.extra_params["api_version"], "2024-06-01");
        assert_eq!(got.name, "New");
    }

    #[test]
    fn no_provider_chosen_keeps_an_ollama_model() {
        let mut ollama = stored();
        ollama.provider_type = ProviderType::Ollama;
        assert_eq!(
            form().apply(&ollama).unwrap().provider_type,
            ProviderType::Ollama
        );
    }

    #[test]
    fn a_changed_provider_is_used() {
        let mut f = form();
        f.provider = Some(ProviderType::Ollama);
        assert_eq!(
            f.apply(&stored()).unwrap().provider_type,
            ProviderType::Ollama
        );
    }

    #[test]
    fn the_api_version_is_set_changed_and_cleared_for_azure() {
        let mut azure = stored();
        azure.provider_type = ProviderType::AzureOpenAI;
        let mut f = form();
        f.api_version = " 2025-01-01 ".to_string();
        let got = f.apply(&azure).unwrap();
        assert_eq!(got.extra_params["api_version"], "2025-01-01");
        f.api_version = "  ".to_string();
        assert!(
            !f.apply(&got)
                .unwrap()
                .extra_params
                .contains_key("api_version")
        );
    }

    #[test]
    fn the_api_version_goes_when_the_provider_is_not_azure() {
        let mut azure = stored();
        azure.provider_type = ProviderType::AzureOpenAI;
        azure
            .extra_params
            .insert("api_version".to_string(), "2024-06-01".to_string());
        let mut f = form();
        f.provider = Some(ProviderType::OpenRouter);
        f.api_version = "2024-06-01".to_string();
        assert!(
            !f.apply(&azure)
                .unwrap()
                .extra_params
                .contains_key("api_version")
        );
    }

    #[test]
    fn other_extra_params_survive() {
        let mut azure = stored();
        azure.provider_type = ProviderType::AzureOpenAI;
        azure
            .extra_params
            .insert("deployment".to_string(), "prod".to_string());
        let mut f = form();
        f.api_version = "2024-06-01".to_string();
        let got = f.apply(&azure).unwrap();
        assert_eq!(got.extra_params["deployment"], "prod");
        assert_eq!(got.extra_params["api_version"], "2024-06-01");
    }

    #[test]
    fn fields_the_form_does_not_show_survive() {
        let mut s = stored();
        s.is_favorite = true;
        s.is_default = true;
        s.supports_images = true;
        s.supports_pdf = true;
        s.cost_per_million_cache_read_tokens = Some(0.5);
        let got = form().apply(&s).unwrap();
        assert_eq!(got.id, "id-1");
        assert!(got.is_favorite && got.is_default);
        assert!(got.supports_images && got.supports_pdf);
        assert_eq!(got.cost_per_million_cache_read_tokens, Some(0.5));
    }

    #[test]
    fn an_empty_name_or_identifier_gives_todays_messages() {
        let mut f = form();
        f.name = "  ".to_string();
        assert_eq!(f.apply(&stored()).unwrap_err(), "Model name is required");
        let mut f = form();
        f.model_identifier = " ".to_string();
        assert_eq!(
            f.apply(&stored()).unwrap_err(),
            "Model identifier is required"
        );
    }
}
