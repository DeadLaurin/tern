package integrations

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strings"
	"time"

	"github.com/tern-agent/tern/internal/safepath"
)

const cfDeployTimeout = 120 * time.Second

// CloudflareDeploy describes the latest Cloudflare Pages/Workers deployment.
type CloudflareDeploy struct {
	ID          string `json:"id,omitempty"`
	URL         string `json:"url,omitempty"`
	Status      string `json:"status,omitempty"`
	Environment string `json:"environment,omitempty"`
	CreatedAt   string `json:"created_at,omitempty"`
}

// CloudflareStatus reports detected Cloudflare Pages/Workers configuration.
type CloudflareStatus struct {
	Detected          bool              `json:"detected"`
	Kind              string            `json:"kind,omitempty"` // "pages" or "workers"
	ProjectName       string            `json:"project_name,omitempty"`
	ConfigFile        string            `json:"config_file,omitempty"`
	PagesDir          string            `json:"pages_dir,omitempty"`
	WranglerAvailable bool              `json:"wrangler_available"`
	LatestDeploy      *CloudflareDeploy `json:"latest_deploy,omitempty"`
	Error             string            `json:"error,omitempty"`
}

var (
	tomlNameRe     = regexp.MustCompile(`(?m)^\s*name\s*=\s*"([^"]+)"`)
	tomlPagesDirRe = regexp.MustCompile(`(?m)^\s*pages_build_output_dir\s*=\s*"([^"]+)"`)
	// cloudflareProjectNameRe matches safe Cloudflare project slugs. Names are
	// interpolated into REST URLs and passed to wrangler, so anything else is
	// rejected rather than escaped-and-hoped-for.
	cloudflareProjectNameRe = regexp.MustCompile(`^[a-zA-Z0-9_-]+$`)
)

func validCloudflareProjectName(name string) bool {
	return cloudflareProjectNameRe.MatchString(name)
}

// findWrangler returns the absolute path of a wrangler on PATH, ignoring
// repo-local binaries (./node_modules/.bin/wrangler) which a malicious
// repository could plant.
func findWrangler(workDir string) (string, bool) {
	p, err := exec.LookPath("wrangler")
	if err != nil || p == "" {
		return "", false
	}
	if !filepath.IsAbs(p) {
		// Relative PATH entries (including ".") are not trustworthy here.
		return "", false
	}
	if strings.TrimSpace(workDir) != "" {
		if contained, err := safepath.IsContained(workDir, p); err != nil || contained {
			return "", false
		}
	}
	return p, true
}

// DetectCloudflare inspects workDir for wrangler.toml / wrangler.json /
// wrangler.jsonc (or Cloudflare Pages configuration) and optional latest
// deployment status.
func DetectCloudflare(ctx context.Context, workDir string) CloudflareStatus {
	st := CloudflareStatus{}
	if strings.TrimSpace(workDir) == "" {
		return st
	}
	_, wranglerOK := findWrangler(workDir)
	st.WranglerAvailable = wranglerOK

	candidates := []string{"wrangler.toml", "wrangler.json", "wrangler.jsonc"}
	for _, name := range candidates {
		full := filepath.Join(workDir, name)
		data, err := os.ReadFile(full)
		if err != nil {
			continue
		}
		st.Detected = true
		st.ConfigFile = name
		if strings.HasSuffix(name, ".toml") {
			if m := tomlNameRe.FindSubmatch(data); len(m) == 2 {
				st.ProjectName = string(m[1])
			}
			if m := tomlPagesDirRe.FindSubmatch(data); len(m) == 2 {
				st.PagesDir = string(m[1])
			}
		} else {
			cleaned := stripJSONComments(string(data))
			var cfg struct {
				Name                string `json:"name"`
				PagesBuildOutputDir string `json:"pages_build_output_dir"`
			}
			if json.Unmarshal([]byte(cleaned), &cfg) == nil {
				st.ProjectName = strings.TrimSpace(cfg.Name)
				st.PagesDir = strings.TrimSpace(cfg.PagesBuildOutputDir)
			}
		}
		if st.PagesDir != "" {
			st.Kind = "pages"
		} else {
			st.Kind = "workers"
		}
		break
	}

	if !st.Detected {
		return st
	}
	if st.ProjectName != "" && !validCloudflareProjectName(st.ProjectName) {
		st.Error = fmt.Sprintf("invalid Cloudflare project name %q: only [a-zA-Z0-9_-] are allowed", st.ProjectName)
		st.ProjectName = ""
	}

	// If CLOUDFLARE_API_TOKEN & CLOUDFLARE_ACCOUNT_ID are set and we have a
	// Pages project name, fetch the latest deployment via Cloudflare REST API.
	token := strings.TrimSpace(os.Getenv("CLOUDFLARE_API_TOKEN"))
	accountID := strings.TrimSpace(os.Getenv("CLOUDFLARE_ACCOUNT_ID"))
	if token != "" && accountID != "" && st.ProjectName != "" && st.Kind == "pages" {
		if dep, err := fetchLatestPagesDeployment(ctx, accountID, token, st.ProjectName); err == nil && dep != nil {
			st.LatestDeploy = dep
		}
	}
	return st
}

func fetchLatestPagesDeployment(ctx context.Context, accountID, token, project string) (*CloudflareDeploy, error) {
	if !validCloudflareProjectName(project) {
		return nil, fmt.Errorf("invalid Cloudflare project name %q", project)
	}
	if strings.ContainsAny(accountID, "/?#") {
		return nil, fmt.Errorf("invalid Cloudflare account id %q", accountID)
	}
	reqCtx, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	apiURL := fmt.Sprintf("https://api.cloudflare.com/client/v4/accounts/%s/pages/projects/%s/deployments?per_page=1",
		url.PathEscape(accountID), url.PathEscape(project))
	req, err := http.NewRequestWithContext(reqCtx, http.MethodGet, apiURL, nil)
	if err != nil {
		return nil, err
	}
	req.Header.Set("Authorization", "Bearer "+token)
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("cloudflare api %d", resp.StatusCode)
	}
	var payload struct {
		Result []struct {
			ID          string `json:"id"`
			URL         string `json:"url"`
			Environment string `json:"environment"`
			CreatedOn   string `json:"created_on"`
			LatestStage struct {
				Status string `json:"status"`
			} `json:"latest_stage"`
		} `json:"result"`
	}
	if err := json.NewDecoder(resp.Body).Decode(&payload); err != nil || len(payload.Result) == 0 {
		return nil, err
	}
	d := payload.Result[0]
	return &CloudflareDeploy{
		ID:          d.ID,
		URL:         d.URL,
		Status:      d.LatestStage.Status,
		Environment: d.Environment,
		CreatedAt:   d.CreatedOn,
	}, nil
}

// DeployCloudflare deploys the detected Cloudflare Pages or Workers project
// using the `wrangler` binary installed on PATH.
func DeployCloudflare(ctx context.Context, workDir string) (string, error) {
	st := DetectCloudflare(ctx, workDir)
	if !st.Detected {
		return "", errors.New("no wrangler.toml, wrangler.json, or wrangler.jsonc found in workspace")
	}
	if st.Error != "" {
		return "", errors.New(st.Error)
	}
	bin, ok := findWrangler(workDir)
	if !ok {
		return "", errors.New("wrangler CLI not found on PATH; install it with: npm i -g wrangler")
	}
	var args []string
	if st.Kind == "pages" && st.PagesDir != "" {
		if strings.HasPrefix(st.PagesDir, "-") {
			return "", fmt.Errorf("invalid pages_build_output_dir %q: must not start with '-'", st.PagesDir)
		}
		resolved, err := safepath.ResolveWorkspacePath(workDir, st.PagesDir)
		if err != nil {
			return "", fmt.Errorf("invalid pages_build_output_dir %q: %w", st.PagesDir, err)
		}
		args = append(args, "pages", "deploy")
		if st.ProjectName != "" {
			// Single-token flag form avoids splitting/injecting options.
			args = append(args, "--project-name="+st.ProjectName)
		}
		args = append(args, "--", resolved)
	} else {
		args = append(args, "deploy")
	}
	out, err := runCmd(ctx, cfDeployTimeout, workDir, bin, args...)
	if err != nil {
		return out, err
	}
	if out == "" {
		return "Cloudflare deployment succeeded.", nil
	}
	return out, nil
}

// FormatCloudflareSummary builds a compact human-readable report for /cf.
func FormatCloudflareSummary(st CloudflareStatus) string {
	if !st.Detected {
		return "No Cloudflare project detected (add wrangler.toml, wrangler.json, or wrangler.jsonc)."
	}
	var b strings.Builder
	name := st.ProjectName
	if name == "" {
		name = "(unnamed)"
	}
	fmt.Fprintf(&b, "Cloudflare %s: %s (%s)", st.Kind, name, st.ConfigFile)
	if st.PagesDir != "" {
		fmt.Fprintf(&b, "\nOutput dir: %s", st.PagesDir)
	}
	if st.WranglerAvailable {
		b.WriteString("\nCLI: wrangler available")
	} else {
		b.WriteString("\nCLI: wrangler not on PATH (install with: npm i -g wrangler)")
	}
	if st.LatestDeploy != nil {
		fmt.Fprintf(&b, "\nLatest deploy: %s (%s)", st.LatestDeploy.Status, st.LatestDeploy.URL)
	}
	return b.String()
}

// stripJSONComments strips // and /* */ comments from JSONC while keeping
// strings intact.
func stripJSONComments(src string) string {
	var out strings.Builder
	inString := false
	escaped := false
	for i := 0; i < len(src); i++ {
		c := src[i]
		if inString {
			out.WriteByte(c)
			if escaped {
				escaped = false
			} else if c == '\\' {
				escaped = true
			} else if c == '"' {
				inString = false
			}
			continue
		}
		if c == '"' {
			inString = true
			out.WriteByte(c)
			continue
		}
		if c == '/' && i+1 < len(src) {
			if src[i+1] == '/' {
				for i < len(src) && src[i] != '\n' {
					i++
				}
				if i < len(src) {
					out.WriteByte('\n')
				}
				continue
			}
			if src[i+1] == '*' {
				i += 2
				for i+1 < len(src) && !(src[i] == '*' && src[i+1] == '/') {
					i++
				}
				i++
				continue
			}
		}
		out.WriteByte(c)
	}
	return out.String()
}
