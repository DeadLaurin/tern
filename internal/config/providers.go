package config

import (
	"net"
	"net/url"
	"strings"
)

// ProviderPreset describes a built-in model provider.
type ProviderPreset struct {
	Name         string
	DisplayName  string
	BaseURL      string
	EnvVar       string
	DefaultModel string
	RequiresKey  bool
	FreeTier     bool
	DataNotice   string
	ExtraHeaders map[string]string
}

// BuiltinProviders returns the built-in provider presets. A fresh slice and
// fresh ExtraHeaders maps are returned on every call so callers can mutate the
// result safely.
func BuiltinProviders() []ProviderPreset {
	presets := []ProviderPreset{
		{
			Name:         "deepseek",
			DisplayName:  "DeepSeek",
			BaseURL:      "https://api.deepseek.com",
			EnvVar:       "DEEPSEEK_API_KEY",
			DefaultModel: "deepseek-flash",
			RequiresKey:  true,
		},
		{
			Name:         "openrouter",
			DisplayName:  "OpenRouter",
			BaseURL:      "https://openrouter.ai/api/v1",
			EnvVar:       "OPENROUTER_API_KEY",
			DefaultModel: "anthropic/claude-sonnet-4",
			RequiresKey:  true,
			FreeTier:     true,
			DataNotice:   "Note: OpenRouter :free models may log prompts/outputs for provider training unless disabled in OpenRouter privacy settings.",
			ExtraHeaders: map[string]string{
				"HTTP-Referer": "https://tern.disgusting.work",
				"X-Title":      "tern",
			},
		},
		{
			Name:         "gemini",
			DisplayName:  "Google Gemini (Free Tier)",
			BaseURL:      "https://generativelanguage.googleapis.com/v1beta/openai",
			EnvVar:       "GEMINI_API_KEY",
			DefaultModel: "gemini-2.5-flash",
			RequiresKey:  true,
			FreeTier:     true,
			DataNotice:   "⚠ Free tier (no credit card, via aistudio.google.com): prompts may be used by Google to improve products — do not send secrets or proprietary code.",
		},
		{
			Name:         "groq",
			DisplayName:  "Groq (Free Tier)",
			BaseURL:      "https://api.groq.com/openai/v1",
			EnvVar:       "GROQ_API_KEY",
			DefaultModel: "llama-3.3-70b-versatile",
			RequiresKey:  true,
			FreeTier:     true,
			DataNotice:   "Free tier available (no credit card, via console.groq.com) with ultra-fast inference and per-minute rate limits.",
		},
		{
			Name:         "openai",
			DisplayName:  "OpenAI",
			BaseURL:      "https://api.openai.com/v1",
			EnvVar:       "OPENAI_API_KEY",
			DefaultModel: "gpt-4.1",
			RequiresKey:  true,
		},
		{
			Name:         "xai",
			DisplayName:  "xAI",
			BaseURL:      "https://api.x.ai/v1",
			EnvVar:       "XAI_API_KEY",
			DefaultModel: "grok-3",
			RequiresKey:  true,
		},
		{
			Name:         "mistral",
			DisplayName:  "Mistral",
			BaseURL:      "https://api.mistral.ai/v1",
			EnvVar:       "MISTRAL_API_KEY",
			DefaultModel: "mistral-large-latest",
			RequiresKey:  true,
		},
		{
			Name:         "together",
			DisplayName:  "Together AI",
			BaseURL:      "https://api.together.xyz/v1",
			EnvVar:       "TOGETHER_API_KEY",
			DefaultModel: "meta-llama/Llama-3.3-70B-Instruct-Turbo",
			RequiresKey:  true,
		},
		{
			Name:         "ollama",
			DisplayName:  "Ollama",
			BaseURL:      "http://localhost:11434/v1",
			EnvVar:       "",
			DefaultModel: "qwen2.5-coder:14b",
			RequiresKey:  false,
			DataNotice:   "Local only — prompts stay on your machine.",
		},
		{
			Name:         "lmstudio",
			DisplayName:  "LM Studio",
			BaseURL:      "http://localhost:1234/v1",
			EnvVar:       "",
			DefaultModel: "local-model",
			RequiresKey:  false,
			DataNotice:   "Local only — prompts stay on your machine.",
		},
	}

	for i := range presets {
		if presets[i].ExtraHeaders != nil {
			headers := make(map[string]string, len(presets[i].ExtraHeaders))
			for k, v := range presets[i].ExtraHeaders {
				headers[k] = v
			}
			presets[i].ExtraHeaders = headers
		}
	}
	return presets
}

// LookupProvider finds a preset by name, case-insensitively.
func LookupProvider(name string) (ProviderPreset, bool) {
	name = strings.TrimSpace(name)
	for _, preset := range BuiltinProviders() {
		if strings.EqualFold(preset.Name, name) {
			return preset, true
		}
	}
	return ProviderPreset{}, false
}

// presetInferenceOrder is the order in which hosts are matched when inferring a
// provider from a base URL. Presets with an empty BaseURL are skipped.
var presetInferenceOrder = []string{
	"gemini",
	"openrouter",
	"openai",
	"groq",
	"xai",
	"mistral",
	"together",
	"deepseek",
	"ollama",
	"lmstudio",
}

// InferProviderFromBaseURL maps a provider base URL to a preset name. An empty
// base URL maps to the default provider, and an unrecognised non-empty base
// URL maps to "custom".
//
// Matching uses the parsed URL host (and port), never a substring search, so
// hosts such as https://evil.example/api.deepseek.com cannot spoof a preset.
func InferProviderFromBaseURL(baseURL string) string {
	trimmed := strings.TrimSpace(baseURL)
	if trimmed == "" {
		return "deepseek"
	}
	u, err := url.Parse(trimmed)
	if err != nil || u.Host == "" {
		return "custom"
	}
	if u.Scheme != "http" && u.Scheme != "https" {
		return "custom"
	}
	for _, name := range presetInferenceOrder {
		if BaseURLMatchesPreset(name, trimmed) {
			return name
		}
	}
	return "custom"
}

// IsLoopbackHost reports whether host (a URL hostname without a port) is the
// literal "localhost" or a loopback IP address. It never performs substring
// matching, so "localhost.evil.example" is not considered loopback.
func IsLoopbackHost(host string) bool {
	host = strings.TrimSpace(host)
	if strings.EqualFold(host, "localhost") {
		return true
	}
	ip := net.ParseIP(strings.Trim(host, "[]"))
	return ip != nil && ip.IsLoopback()
}

// BaseURLMatchesPreset reports whether baseURL resolves to exactly the host and
// port of the named provider preset. It returns false for unknown providers or
// unparseable URLs.
func BaseURLMatchesPreset(providerName, baseURL string) bool {
	preset, ok := LookupProvider(providerName)
	if !ok || strings.TrimSpace(preset.BaseURL) == "" {
		return false
	}
	return baseURLMatches(baseURL, preset.BaseURL)
}

// IsCanonicalPresetBaseURL is an alias for BaseURLMatchesPreset, kept for
// callers that prefer an explicit name at security boundaries.
func IsCanonicalPresetBaseURL(providerName, baseURL string) bool {
	return BaseURLMatchesPreset(providerName, baseURL)
}

func baseURLMatches(candidate, canonical string) bool {
	cu, err := url.Parse(strings.TrimSpace(candidate))
	if err != nil || cu.Host == "" {
		return false
	}
	pu, err := url.Parse(strings.TrimSpace(canonical))
	if err != nil || pu.Host == "" {
		return false
	}
	if !strings.EqualFold(cu.Scheme, pu.Scheme) {
		return false
	}

	cHost := strings.ToLower(cu.Hostname())
	pHost := strings.ToLower(pu.Hostname())
	if IsLoopbackHost(pHost) {
		if !IsLoopbackHost(cHost) {
			return false
		}
	} else if cHost != pHost {
		return false
	}

	return normalizedPort(cu) == normalizedPort(pu)
}

func normalizedPort(u *url.URL) string {
	if port := u.Port(); port != "" {
		return port
	}
	switch strings.ToLower(u.Scheme) {
	case "http":
		return "80"
	case "https":
		return "443"
	default:
		return ""
	}
}
