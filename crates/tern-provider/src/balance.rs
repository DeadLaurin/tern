//! Account / credit balance reporting.
//!
//! DeepSeek exposes `/user/balance`, OpenRouter exposes `/credits` (falling
//! back to `/auth/key`), and free or local providers simply report a free
//! tier. Everything else is unsupported.

use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::ACCEPT;
use serde::{Deserialize, Serialize};

use crate::deepseek::{DEFAULT_DEEPSEEK_BASE_URL, DeepSeekClient, read_limited};
use crate::types::ProviderError;

/// Default OpenRouter API base URL.
pub const DEFAULT_OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// One currency entry returned by a multi-currency provider such as DeepSeek
/// (CNY and/or USD).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CurrencyBalance {
    pub currency: String,
    pub total: f64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub granted: f64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub topped_up: f64,
}

/// Remaining account or API-key credit balance reported by a model provider.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BalanceInfo {
    pub provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub currency: String,
    pub remaining: f64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub total: f64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub used: f64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub granted: f64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub topped_up: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub balances: Vec<CurrencyBalance>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_limit: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_free_tier: bool,
    pub available: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

fn is_zero_f64(value: &f64) -> bool {
    *value == 0.0
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl BalanceInfo {
    /// Returns a short human-readable summary of the balance suitable for
    /// status bars and sidebars (for example `¥11.00 CNY left`,
    /// `$12.34 USD left`, `free tier`, `unlimited`).
    pub fn format_compact(&self) -> String {
        if !self.balances.is_empty() {
            let non_zero: Vec<String> = self
                .balances
                .iter()
                .filter(|balance| balance.total > 0.0)
                .map(|balance| format_currency_amount(balance.total, &balance.currency))
                .collect();
            if !non_zero.is_empty() {
                return format!("{} left", non_zero.join(" · "));
            }
            let first = &self.balances[0];
            return format!(
                "{} left",
                format_currency_amount(first.total, &first.currency)
            );
        }
        if self.has_limit {
            return format!(
                "{} left",
                format_currency_amount(self.remaining, &self.currency)
            );
        }
        if self.is_free_tier {
            return "free tier".to_string();
        }
        if self.available {
            return "unlimited".to_string();
        }
        "unavailable".to_string()
    }
}

/// Formats an amount with its currency symbol.
pub fn format_currency_amount(amount: f64, currency: &str) -> String {
    let currency = currency.trim().to_ascii_uppercase();
    match currency.as_str() {
        "" | "USD" => format!("${amount:.2} USD"),
        "CNY" | "RMB" => format!("¥{amount:.2} CNY"),
        "EUR" => format!("€{amount:.2} EUR"),
        "GBP" => format!("£{amount:.2} GBP"),
        other => format!("{amount:.2} {other}"),
    }
}

/// Optional interface implemented by providers that can report remaining
/// account or API-key credits.
#[async_trait]
pub trait BalanceChecker: Send + Sync {
    async fn get_balance(&self) -> Result<BalanceInfo, ProviderError>;
}

#[async_trait]
impl BalanceChecker for DeepSeekClient {
    async fn get_balance(&self) -> Result<BalanceInfo, ProviderError> {
        fetch_balance(self).await
    }
}

impl DeepSeekClient {
    /// Fetches the remaining credit balance for the configured provider.
    ///
    /// This is the inherent convenience form of [`fetch_balance`].
    pub async fn get_balance(&self) -> Result<BalanceInfo, ProviderError> {
        fetch_balance(self).await
    }

    pub(crate) fn effective_balance_provider(&self) -> String {
        let provider = self.provider_name.trim().to_ascii_lowercase();
        if !provider.is_empty() {
            return provider;
        }
        let raw = self.base_url.trim().to_ascii_lowercase();
        if raw.is_empty() {
            return "deepseek".to_string();
        }
        if raw.contains("openrouter.ai") {
            return "openrouter".to_string();
        }
        if raw.contains("pollinations.ai") {
            return "free".to_string();
        }
        if is_loopback_url(&raw) {
            return "local".to_string();
        }
        "deepseek".to_string()
    }

    fn deepseek_balance_endpoint(&self) -> String {
        let base = if self.base_url.trim().is_empty() {
            DEFAULT_DEEPSEEK_BASE_URL
        } else {
            self.base_url.trim()
        };
        let mut base = base.trim_end_matches('/').to_string();
        if base.to_ascii_lowercase().ends_with("/v1") {
            base.truncate(base.len() - "/v1".len());
            base = base.trim_end_matches('/').to_string();
        }
        format!("{base}/user/balance")
    }

    fn openrouter_base_url(&self) -> String {
        let base = if self.base_url.trim().is_empty() {
            DEFAULT_OPENROUTER_BASE_URL
        } else {
            self.base_url.trim()
        };
        base.trim_end_matches('/').to_string()
    }
}

/// Returns whether a URL points at the local machine.
pub fn is_loopback_url(raw: &str) -> bool {
    let Ok(url) = url::Url::parse(raw.trim()) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// Fetches the remaining credit balance for the configured provider.
pub async fn fetch_balance(client: &DeepSeekClient) -> Result<BalanceInfo, ProviderError> {
    match client.effective_balance_provider().as_str() {
        "deepseek" => get_deepseek_balance(client).await,
        "openrouter" => get_openrouter_balance(client).await,
        "free" | "ollama" | "lmstudio" | "local" => Ok(BalanceInfo {
            provider: client.effective_balance_provider(),
            is_free_tier: true,
            available: true,
            note: "free / local — no paid balance".to_string(),
            ..BalanceInfo::default()
        }),
        _ => Err(ProviderError::BalanceUnsupported),
    }
}

async fn do_balance_get(
    client: &DeepSeekClient,
    endpoint: &str,
) -> Result<reqwest::Response, ProviderError> {
    let http = client.http_client_for(Some(Duration::from_secs(12)))?;
    client
        .apply_headers(http.get(endpoint).header(ACCEPT, "application/json"), true)
        .send()
        .await
        .map_err(|err| ProviderError::Request(format!("fetch balance: {err}")))
}

async fn get_deepseek_balance(client: &DeepSeekClient) -> Result<BalanceInfo, ProviderError> {
    let mut response = do_balance_get(client, &client.deepseek_balance_endpoint()).await?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        let api_error = client.read_api_error(response).await;
        return Err(ProviderError::Api(api_error));
    }
    let body = read_limited(&mut response, 1 << 20)
        .await
        .map_err(|err| ProviderError::Request(format!("read deepseek balance response: {err}")))?;

    #[derive(Deserialize)]
    struct Payload {
        #[serde(default)]
        is_available: bool,
        #[serde(default)]
        balance_infos: Vec<Entry>,
    }
    #[derive(Deserialize, Default)]
    struct Entry {
        #[serde(default)]
        currency: String,
        #[serde(default)]
        total_balance: String,
        #[serde(default)]
        granted_balance: String,
        #[serde(default)]
        topped_up_balance: String,
    }

    let payload: Payload = serde_json::from_slice(&body)
        .map_err(|err| ProviderError::Decode(format!("decode deepseek balance response: {err}")))?;

    let mut info = BalanceInfo {
        provider: "deepseek".to_string(),
        available: payload.is_available,
        has_limit: true,
        ..BalanceInfo::default()
    };
    if payload.balance_infos.is_empty() {
        return Ok(info);
    }

    let mut balances = Vec::with_capacity(payload.balance_infos.len());
    for entry in payload.balance_infos {
        let total = parse_optional_float(&entry.total_balance)
            .map_err(|err| ProviderError::Decode(format!("parse deepseek total_balance: {err}")))?;
        let granted = parse_optional_float(&entry.granted_balance).map_err(|err| {
            ProviderError::Decode(format!("parse deepseek granted_balance: {err}"))
        })?;
        let topped_up = parse_optional_float(&entry.topped_up_balance).map_err(|err| {
            ProviderError::Decode(format!("parse deepseek topped_up_balance: {err}"))
        })?;
        balances.push(CurrencyBalance {
            currency: entry.currency.trim().to_ascii_uppercase(),
            total,
            granted,
            topped_up,
        });
    }
    info.balances = balances;

    // Pick the primary balance: prefer the first currency with a positive
    // balance (e.g. CNY), then prefer USD if it has a positive balance,
    // falling back to the first entry.
    let mut chosen = info.balances[0].clone();
    if let Some(found) = info.balances.iter().find(|balance| balance.total > 0.0) {
        chosen = found.clone();
    }
    if let Some(found) = info
        .balances
        .iter()
        .find(|balance| balance.currency == "USD" && balance.total > 0.0)
    {
        chosen = found.clone();
    }

    info.currency = chosen.currency;
    info.remaining = chosen.total;
    info.granted = chosen.granted;
    info.topped_up = chosen.topped_up;
    Ok(info)
}

async fn get_openrouter_balance(client: &DeepSeekClient) -> Result<BalanceInfo, ProviderError> {
    let base = client.openrouter_base_url();

    let mut response = do_balance_get(client, &format!("{base}/credits")).await?;
    if response.status().as_u16() == 200 {
        let body = read_limited(&mut response, 1 << 20).await.map_err(|err| {
            ProviderError::Request(format!("read openrouter credits response: {err}"))
        })?;
        #[derive(Deserialize)]
        struct Payload {
            #[serde(default)]
            data: Data,
        }
        #[derive(Deserialize, Default)]
        struct Data {
            #[serde(default)]
            total_credits: f64,
            #[serde(default)]
            total_usage: f64,
        }
        let payload: Payload = serde_json::from_slice(&body).map_err(|err| {
            ProviderError::Decode(format!("decode openrouter credits response: {err}"))
        })?;
        let remaining = (payload.data.total_credits - payload.data.total_usage).max(0.0);
        return Ok(BalanceInfo {
            provider: "openrouter".to_string(),
            currency: "USD".to_string(),
            remaining,
            total: payload.data.total_credits,
            used: payload.data.total_usage,
            available: remaining > 0.0,
            has_limit: true,
            ..BalanceInfo::default()
        });
    }
    // Drain the failed credits response before trying the fallback endpoint.
    let _ = read_limited(&mut response, 64 << 10).await;
    drop(response);

    let mut key_response = do_balance_get(client, &format!("{base}/auth/key")).await?;
    let status = key_response.status().as_u16();
    if !(200..300).contains(&status) {
        let api_error = client.read_api_error(key_response).await;
        return Err(ProviderError::Api(api_error));
    }
    let body = read_limited(&mut key_response, 1 << 20)
        .await
        .map_err(|err| {
            ProviderError::Request(format!("read openrouter auth/key response: {err}"))
        })?;

    #[derive(Deserialize)]
    struct Payload {
        #[serde(default)]
        data: Data,
    }
    #[derive(Deserialize, Default)]
    struct Data {
        #[serde(default)]
        limit: Option<f64>,
        #[serde(default)]
        limit_remaining: Option<f64>,
        #[serde(default)]
        usage: f64,
        #[serde(default)]
        is_free_tier: bool,
    }
    let payload: Payload = serde_json::from_slice(&body).map_err(|err| {
        ProviderError::Decode(format!("decode openrouter auth/key response: {err}"))
    })?;

    let mut info = BalanceInfo {
        provider: "openrouter".to_string(),
        currency: "USD".to_string(),
        used: payload.data.usage,
        is_free_tier: payload.data.is_free_tier,
        available: true,
        ..BalanceInfo::default()
    };
    if let Some(limit_remaining) = payload.data.limit_remaining {
        let remaining = limit_remaining.max(0.0);
        info.remaining = remaining;
        info.has_limit = true;
        info.available = limit_remaining > 0.0;
        if let Some(limit) = payload.data.limit {
            info.total = limit;
        }
    }
    Ok(info)
}

fn parse_optional_float(raw: &str) -> Result<f64, std::num::ParseFloatError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(0.0);
    }
    raw.parse::<f64>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestRequest, TestResponse, TestServer};
    use std::sync::Mutex;

    #[tokio::test]
    async fn deepseek_balance_usd_and_cny() {
        let requests = std::sync::Arc::new(Mutex::new(Vec::<TestRequest>::new()));
        let captured = requests.clone();
        let server = TestServer::spawn(move |request: TestRequest| {
            captured.lock().unwrap().push(request);
            TestResponse::json(
                r#"{
                    "is_available": true,
                    "balance_infos": [
                        {"currency": "CNY", "total_balance": "45.00", "granted_balance": "5.00", "topped_up_balance": "40.00"},
                        {"currency": "USD", "total_balance": "12.34", "granted_balance": "2.00", "topped_up_balance": "10.34"}
                    ]
                }"#,
            )
        })
        .await;

        let client = DeepSeekClient::new_openai_compat(
            "deepseek",
            format!("{}/v1/", server.base_url()),
            "sk-ds-123\r\n",
            std::iter::empty(),
        );
        let balance = fetch_balance(&client).await.expect("balance");
        {
            let requests = requests.lock().unwrap();
            let request = requests.first().expect("request recorded");
            assert_eq!(request.path, "/user/balance");
            assert_eq!(request.header("authorization"), Some("Bearer sk-ds-123"));
        }
        assert_eq!(balance.currency, "USD");
        assert_eq!(balance.remaining, 12.34);
        assert_eq!(balance.granted, 2.0);
        assert_eq!(balance.topped_up, 10.34);
        assert!(balance.available);
        assert!(balance.has_limit);
        assert_eq!(balance.balances.len(), 2);
        assert_eq!(balance.format_compact(), "¥45.00 CNY · $12.34 USD left");
    }

    #[tokio::test]
    async fn deepseek_balance_prefers_cny_when_usd_zero() {
        let server = TestServer::spawn(move |_request: TestRequest| {
            TestResponse::json(
                r#"{
                    "is_available": true,
                    "balance_infos": [
                        {"currency": "CNY", "total_balance": "11.00", "granted_balance": "0.00", "topped_up_balance": "11.00"},
                        {"currency": "USD", "total_balance": "0.00", "granted_balance": "0.00", "topped_up_balance": "0.00"}
                    ]
                }"#,
            )
        })
        .await;

        let client = DeepSeekClient::new_openai_compat(
            "deepseek",
            server.base_url(),
            "sk-ds-cny",
            std::iter::empty(),
        );
        let balance = fetch_balance(&client).await.expect("balance");
        assert_eq!(balance.currency, "CNY");
        assert_eq!(balance.remaining, 11.0);
        assert_eq!(balance.format_compact(), "¥11.00 CNY left");
    }

    #[tokio::test]
    async fn deepseek_balance_empty_infos() {
        let server = TestServer::spawn(move |_request: TestRequest| {
            TestResponse::json(r#"{"is_available": false, "balance_infos": []}"#)
        })
        .await;
        let client = DeepSeekClient::new_openai_compat(
            "deepseek",
            server.base_url(),
            "k",
            std::iter::empty(),
        );
        let balance = fetch_balance(&client).await.expect("balance");
        assert_eq!(balance.provider, "deepseek");
        assert!(!balance.available);
        assert!(balance.has_limit);
        assert!(balance.balances.is_empty());
        assert_eq!(balance.format_compact(), "$0.00 USD left");
    }

    #[tokio::test]
    async fn openrouter_credits_endpoint() {
        let server = TestServer::spawn(move |request: TestRequest| {
            if request.path != "/v1/credits" {
                TestResponse::new(404, "not found")
            } else {
                TestResponse::json(r#"{"data":{"total_credits":10.0,"total_usage":2.45}}"#)
            }
        })
        .await;
        let client = DeepSeekClient::new_openai_compat(
            "openrouter",
            format!("{}/v1", server.base_url()),
            "sk-or-test",
            std::iter::empty(),
        );
        let balance = fetch_balance(&client).await.expect("balance");
        assert!((balance.remaining - 7.55).abs() < 0.02, "{balance:?}");
        assert_eq!(balance.total, 10.0);
        assert_eq!(balance.used, 2.45);
        assert!(balance.available);
        assert_eq!(balance.format_compact(), "$7.55 USD left");
    }

    #[tokio::test]
    async fn openrouter_auth_key_fallback() {
        let server = TestServer::spawn(move |request: TestRequest| match request.path.as_str() {
            "/v1/credits" => TestResponse::new(403, ""),
            "/v1/auth/key" => TestResponse::json(
                r#"{"data":{"limit":5.0,"limit_remaining":3.25,"usage":1.75,"is_free_tier":false}}"#,
            ),
            _ => TestResponse::new(404, "not found"),
        })
        .await;
        let client = DeepSeekClient::new_openai_compat(
            "openrouter",
            format!("{}/v1", server.base_url()),
            "sk-or-test",
            std::iter::empty(),
        );
        let balance = fetch_balance(&client).await.expect("balance");
        assert!(balance.has_limit);
        assert_eq!(balance.remaining, 3.25);
        assert_eq!(balance.total, 5.0);
        assert_eq!(balance.used, 1.75);
        assert!(balance.available);
        assert_eq!(balance.format_compact(), "$3.25 USD left");
    }

    #[tokio::test]
    async fn openrouter_surfaces_api_errors() {
        let server = TestServer::spawn(move |_request: TestRequest| {
            TestResponse::new(401, r#"{"error":{"message":"no key"}}"#)
        })
        .await;
        let client = DeepSeekClient::new_openai_compat(
            "openrouter",
            server.base_url(),
            "bad",
            std::iter::empty(),
        );
        let error = fetch_balance(&client).await.expect_err("must fail");
        assert!(error.is_unauthorized(), "{error}");
    }

    #[tokio::test]
    async fn free_local_and_unsupported_providers() {
        let free = DeepSeekClient::new_openai_compat(
            "free",
            "https://text.pollinations.ai/openai",
            "",
            std::iter::empty(),
        );
        let balance = fetch_balance(&free).await.expect("free balance");
        assert!(balance.is_free_tier);
        assert!(balance.available);
        assert_eq!(balance.format_compact(), "free tier");

        let local = DeepSeekClient::default().with_base_url("http://127.0.0.1:11434/v1");
        let balance = fetch_balance(&local).await.expect("local balance");
        assert_eq!(balance.provider, "local");
        assert!(balance.is_free_tier);

        let openai = DeepSeekClient::new_openai_compat(
            "openai",
            "https://api.openai.com/v1",
            "sk-test",
            std::iter::empty(),
        );
        assert_eq!(
            fetch_balance(&openai).await.expect_err("unsupported"),
            ProviderError::BalanceUnsupported
        );
    }

    #[test]
    fn effective_provider_inference() {
        assert_eq!(
            DeepSeekClient::default().effective_balance_provider(),
            "deepseek"
        );
        assert_eq!(
            DeepSeekClient::default()
                .with_base_url("https://openrouter.ai/api/v1")
                .effective_balance_provider(),
            "openrouter"
        );
        assert_eq!(
            DeepSeekClient::default()
                .with_base_url("https://text.pollinations.ai/openai")
                .effective_balance_provider(),
            "free"
        );
        assert_eq!(
            DeepSeekClient::default()
                .with_base_url("http://localhost:1234/v1")
                .effective_balance_provider(),
            "local"
        );
        assert_eq!(
            DeepSeekClient::default()
                .with_base_url("http://[::1]:1234/v1")
                .effective_balance_provider(),
            "local"
        );
        assert_eq!(
            DeepSeekClient::default()
                .with_base_url("https://api.example.com")
                .with_provider_name("OpenRouter")
                .effective_balance_provider(),
            "openrouter"
        );
    }

    #[test]
    fn formats_currencies_and_compact_balances() {
        assert_eq!(format_currency_amount(12.3, "usd"), "$12.30 USD");
        assert_eq!(format_currency_amount(12.3, ""), "$12.30 USD");
        assert_eq!(format_currency_amount(11.0, "cny"), "¥11.00 CNY");
        assert_eq!(format_currency_amount(11.0, "rmb"), "¥11.00 CNY");
        assert_eq!(format_currency_amount(1.5, "eur"), "€1.50 EUR");
        assert_eq!(format_currency_amount(1.5, "gbp"), "£1.50 GBP");
        assert_eq!(format_currency_amount(1.5, "jpy"), "1.50 JPY");

        let mut info = BalanceInfo::default();
        assert_eq!(info.format_compact(), "unavailable");
        info.available = true;
        assert_eq!(info.format_compact(), "unlimited");
        info.is_free_tier = true;
        assert_eq!(info.format_compact(), "free tier");
        info.has_limit = true;
        info.currency = "USD".into();
        info.remaining = 1.0;
        assert_eq!(info.format_compact(), "$1.00 USD left");
    }

    #[test]
    fn loopback_detection() {
        assert!(is_loopback_url("http://localhost:8080"));
        assert!(is_loopback_url("http://127.0.0.1:8080/v1"));
        assert!(is_loopback_url("http://[::1]:8080"));
        assert!(!is_loopback_url("https://example.com"));
        assert!(!is_loopback_url("not a url"));
    }

    #[test]
    fn balance_info_serializes_with_omitted_empty_fields() {
        let info = BalanceInfo {
            provider: "deepseek".into(),
            currency: "USD".into(),
            remaining: 1.5,
            available: true,
            ..BalanceInfo::default()
        };
        let value = serde_json::to_value(&info).unwrap();
        assert_eq!(value["provider"], "deepseek");
        assert_eq!(value["remaining"], 1.5);
        assert_eq!(value["available"], true);
        assert!(value.get("balances").is_none());
        assert!(value.get("has_limit").is_none());

        let back: BalanceInfo = serde_json::from_value(value).unwrap();
        assert_eq!(back, info);
    }
}
