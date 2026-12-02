// Package serve implements tern's lightweight, LAN-accessible web UI.
//
// The server is a thin transport over an already-wired agent.Agent: it streams
// the agent's Event bus to browsers over Server-Sent Events, accepts prompts,
// steering messages and cancellations, and resolves tool approvals from the
// browser. It has no external dependencies beyond the Go standard library and
// tern's own packages.
package serve

import (
	"context"
	_ "embed"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"strings"
	"sync"
	"time"

	"github.com/tern-agent/tern/internal/agent"
	"github.com/tern-agent/tern/internal/checkpoint"
	"github.com/tern-agent/tern/internal/config"
	"github.com/tern-agent/tern/internal/ext"
	"github.com/tern-agent/tern/internal/permission"
	"github.com/tern-agent/tern/internal/provider"
	"github.com/tern-agent/tern/internal/session"
	"github.com/tern-agent/tern/internal/subagent"
	"github.com/tern-agent/tern/internal/theme"
	"github.com/tern-agent/tern/internal/tools"
)

//go:embed ui.html
var uiHTML []byte

// sseKeepAlive is how often a comment frame is written to idle SSE clients.
const sseKeepAlive = 20 * time.Second

// Options configures a Server. Agent is required for any real work; the
// remaining fields are optional but make the status and history endpoints
// complete.
type Options struct {
	Context context.Context
	Agent   *agent.Agent
	Session *session.Session
	Store   *session.Store
	Config  *config.Config
	// Permissions is tern's permission evaluator. (There is no
	// permission.Manager type in this codebase.)
	Permissions         *permission.Evaluator
	Checkpoints         *checkpoint.Store
	Subagents           *subagent.Manager
	MCP                 *ext.Manager
	Todos               *tools.TodoStore
	OnConfigureProvider func(providerName, baseURL, apiKey, model string) error
	Version             string
	WorkDir             string
	GlobalConfigDir     string
	// Password enables password authentication when non-empty.
	Password string
	// AuthEnabled forces authentication on or off. When Password is set,
	// authentication is enabled regardless.
	AuthEnabled bool
	// AllowedHosts extends the Host header allow-list (for example a custom
	// reverse-proxy hostname). Loopback and local interface addresses are
	// always permitted.
	AllowedHosts []string
}

// Server is the HTTP handler set for `tern serve`.
type Server struct {
	Agent               *agent.Agent
	Session             *session.Session
	Store               *session.Store
	Config              *config.Config
	Permissions         *permission.Evaluator
	Checkpoints         *checkpoint.Store
	Subagents           *subagent.Manager
	MCP                 *ext.Manager
	Todos               *tools.TodoStore
	OnConfigureProvider func(providerName, baseURL, apiKey, model string) error
	Version             string
	WorkDir             string
	GlobalConfigDir     string
	Password            string
	AuthEnabled         bool
	allowedHosts        []string

	auth   *authManager
	ctx    context.Context
	cancel context.CancelFunc

	mu              sync.Mutex
	providerMu      sync.RWMutex
	running         bool
	busy            bool
	cancelTurn      context.CancelFunc
	model           string
	effort          string
	usage           provider.Usage
	totalCost       float64
	cacheHit        float64
	contextTokens   int
	tokensPerSec    float64
	startedAt       time.Time
	clients         map[*sseClient]struct{}
	approvals       map[string]*pendingApproval
	approvalOrder   []string
	pending         *approvalWire
	turnAutoApprove bool
	sessionAllowAll bool
	asks            map[string]*pendingAsk
	pendingAsk      *askWire
	queued          []queuedPrompt
	holdQueue       bool
}

// sseClient is one connected event-stream. token binds it to the browser
// session so logout/expiry can tear it down; done is closed to ask the writer
// to stop.
type sseClient struct {
	ch     chan sseFrame
	token  string
	done   chan struct{}
	closed bool
}

type queuedPrompt struct {
	text        string
	attachments []provider.ContentPart
}

type askWire struct {
	ID       string   `json:"id"`
	Question string   `json:"question"`
	Options  []string `json:"options,omitempty"`
}

type pendingAsk struct {
	wire askWire
	ch   chan string
}

// sseFrame is one Server-Sent Event ready for the wire.
type sseFrame struct {
	event string
	data  []byte
}

// approvalWire is the JSON shape sent to browsers for tool approvals.
type approvalWire struct {
	ID        string          `json:"id"`
	ToolName  string          `json:"tool_name"`
	Args      json.RawMessage `json:"args,omitempty"`
	Reason    string          `json:"reason,omitempty"`
	Path      string          `json:"path,omitempty"`
	Command   string          `json:"command,omitempty"`
	Diff      string          `json:"diff,omitempty"`
	IsWeb     bool            `json:"is_web,omitempty"`
	ReadOnly  bool            `json:"read_only,omitempty"`
	SessionID string          `json:"session_id,omitempty"`
}

// approvalDecision is a resolved approval sent back to the waiting agent.
type approvalDecision struct {
	allow    bool
	decision string
}

type pendingApproval struct {
	wire approvalWire
	ch   chan approvalDecision
}

// New builds a Server and wires the agent's event and approval callbacks.
func New(opts Options) *Server {
	ctx := opts.Context
	if ctx == nil {
		ctx = context.Background()
	}
	ctx, cancel := context.WithCancel(ctx)

	s := &Server{
		Agent:               opts.Agent,
		Session:             opts.Session,
		Store:               opts.Store,
		Config:              opts.Config,
		Permissions:         opts.Permissions,
		Checkpoints:         opts.Checkpoints,
		Subagents:           opts.Subagents,
		MCP:                 opts.MCP,
		Todos:               opts.Todos,
		OnConfigureProvider: opts.OnConfigureProvider,
		Version:             opts.Version,
		WorkDir:             opts.WorkDir,
		GlobalConfigDir:     opts.GlobalConfigDir,
		Password:            opts.Password,
		AuthEnabled:         opts.AuthEnabled || strings.TrimSpace(opts.Password) != "",
		allowedHosts:        append([]string(nil), opts.AllowedHosts...),

		auth:      newAuthManager(opts.Password, opts.AuthEnabled || strings.TrimSpace(opts.Password) != ""),
		ctx:       ctx,
		cancel:    cancel,
		startedAt: time.Now(),
		clients:   make(map[*sseClient]struct{}),
		approvals: make(map[string]*pendingApproval),
		asks:      make(map[string]*pendingAsk),
	}

	if s.Config == nil && s.Agent != nil {
		s.Config = s.Agent.Config
	}
	if s.Config == nil {
		s.Config = config.Default()
	}
	if s.WorkDir == "" && s.Agent != nil {
		s.WorkDir = s.Agent.WorkDir
	}
	if s.Session == nil && s.Agent != nil {
		s.Session = s.Agent.Session
	}
	if s.Permissions == nil && s.Agent != nil {
		s.Permissions = s.Agent.Permissions
	}

	s.model = s.Config.Model
	s.effort = s.Config.ReasoningEffort

	// Seed accounting from the session (or the agent) before any turn runs, so
	// the first status request already shows restored usage.
	if s.Session != nil {
		s.usage, s.totalCost = s.Session.Usage()
	} else if s.Agent != nil {
		s.usage, s.totalCost = s.Agent.TotalUsage()
	}
	s.cacheHit = cacheHitRate(s.usage)
	if s.Agent != nil {
		s.contextTokens = s.Agent.ContextTokens()
		s.Agent.OnEvent = s.onEvent
		s.Agent.OnApprove = s.onApprove
		s.Agent.OnAskUser = s.onAskUser
	}
	if s.Subagents != nil {
		s.Subagents.Approvals().SetApprover(s.onSubagentApprove)
	}
	return s
}

// Close stops any active turn and releases SSE connections.
func (s *Server) Close() {
	if s == nil || s.cancel == nil {
		return
	}
	s.mu.Lock()
	cancelTurn := s.cancelTurn
	s.mu.Unlock()
	if cancelTurn != nil {
		cancelTurn()
	}
	s.cancel()
}

// beginBusy atomically claims exclusive use for a mutating request that must
// not overlap a running turn or another mutation. It never blocks.
func (s *Server) beginBusy() bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.running || s.busy {
		return false
	}
	s.busy = true
	return true
}

// endBusy releases a beginBusy claim.
func (s *Server) endBusy() {
	s.mu.Lock()
	s.busy = false
	s.mu.Unlock()
}

// beginExclusiveTurn atomically claims both the busy slot and the running flag
// for operations such as compaction that must be exclusive with a turn.
func (s *Server) beginExclusiveTurn() bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.running || s.busy {
		return false
	}
	s.busy = true
	s.running = true
	return true
}

// endExclusiveTurn releases a beginExclusiveTurn claim.
func (s *Server) endExclusiveTurn() {
	s.mu.Lock()
	s.running = false
	s.busy = false
	s.mu.Unlock()
}

// Handler returns the complete HTTP handler including the auth middleware.
func (s *Server) Handler() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("/", s.handleIndex)
	mux.HandleFunc("/theme.css", s.handleThemeCSS)
	mux.HandleFunc("/api/auth/status", s.handleAuthStatus)
	mux.HandleFunc("/api/login", s.handleLogin)
	mux.HandleFunc("/api/logout", s.handleLogout)
	mux.HandleFunc("/api/status", s.handleStatus)
	mux.HandleFunc("/api/history", s.handleHistory)
	mux.HandleFunc("/api/events", s.handleEvents)
	mux.HandleFunc("/api/prompt", s.handlePrompt)
	mux.HandleFunc("/api/steer", s.handleSteer)
	mux.HandleFunc("/api/queue", s.handleQueue)
	mux.HandleFunc("/api/cancel", s.handleCancel)
	mux.HandleFunc("/api/approve", s.handleApprove)
	mux.HandleFunc("/api/ask", s.handleAsk)
	mux.HandleFunc("/api/model", s.handleModel)
	mux.HandleFunc("/api/models", s.handleModels)
	mux.HandleFunc("/api/providers", s.handleProviders)
	mux.HandleFunc("/api/provider", s.handleSetProvider)
	mux.HandleFunc("/api/balance", s.handleBalance)
	mux.HandleFunc("/api/permission", s.handlePermission)
	mux.HandleFunc("/api/compact", s.handleCompact)
	mux.HandleFunc("/api/changelog", s.handleChangelog)
	mux.HandleFunc("/api/config", s.handleConfig)
	mux.HandleFunc("/api/skills", s.handleSkills)
	mux.HandleFunc("/api/plugins", s.handlePlugins)
	mux.HandleFunc("/api/sessions", s.handleSessions)
	mux.HandleFunc("/api/sessions/resume", s.handleResumeSession)
	mux.HandleFunc("/api/sessions/new", s.handleNewSession)
	mux.HandleFunc("/api/sessions/clear", s.handleClearSessions)
	mux.HandleFunc("/api/sessions/rename", s.handleRenameSession)
	mux.HandleFunc("/api/sessions/fork", s.handleForkSession)
	mux.HandleFunc("/api/sessions/delete", s.handleDeleteSession)
	mux.HandleFunc("/api/checkpoints", s.handleCheckpoints)
	mux.HandleFunc("/api/rewind", s.handleRewind)
	mux.HandleFunc("/api/export", s.handleExport)
	mux.HandleFunc("/api/mcp", s.handleMCP)
	mux.HandleFunc("/api/steps", s.handleSteps)
	mux.HandleFunc("/api/subagents/transcript", s.handleSubagentTranscript)
	mux.HandleFunc("/api/subagents/cancel", s.handleSubagentCancel)
	mux.HandleFunc("/api/undo", s.handleUndo)
	mux.HandleFunc("/api/git/status", s.handleGitStatus)
	mux.HandleFunc("/api/git/diff", s.handleGitDiff)
	mux.HandleFunc("/api/git/stage", s.handleGitStage)
	mux.HandleFunc("/api/git/unstage", s.handleGitUnstage)
	mux.HandleFunc("/api/git/commit", s.handleGitCommit)
	mux.HandleFunc("/api/git/push", s.handleGitPush)
	mux.HandleFunc("/api/git/commit-message", s.handleGitCommitMessage)
	mux.HandleFunc("/api/github/pr", s.handleGitHubPR)
	mux.HandleFunc("/api/github/action", s.handleGitHubAction)
	mux.HandleFunc("/api/cloudflare/deploy", s.handleCloudflareDeploy)
	return s.securityHeadersMiddleware(s.hostMiddleware(s.csrfMiddleware(s.authMiddleware(mux))))
}

// ---------------------------------------------------------------------------
// Static UI
// ---------------------------------------------------------------------------

func (s *Server) handleIndex(w http.ResponseWriter, r *http.Request) {
	if r.URL.Path != "/" {
		http.NotFound(w, r)
		return
	}
	if r.Method != http.MethodGet && r.Method != http.MethodHead {
		writeError(w, http.StatusMethodNotAllowed, "method not allowed")
		return
	}
	w.Header().Set("Content-Type", "text/html; charset=utf-8")
	w.Header().Set("Cache-Control", "no-cache")
	_, _ = w.Write(uiHTML)
}

func (s *Server) handleThemeCSS(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet && r.Method != http.MethodHead {
		writeError(w, http.StatusMethodNotAllowed, "method not allowed")
		return
	}
	// Never expose a workspace-authored theme to unauthenticated clients: a
	// custom theme can contain data/URLs pulled from the user's environment.
	if s.auth != nil && s.auth.Enabled() && !s.authorized(r) {
		writeError(w, http.StatusUnauthorized, "authentication required")
		return
	}
	w.Header().Set("Content-Type", "text/css; charset=utf-8")
	w.Header().Set("Cache-Control", "no-cache")
	loaded, err := theme.Load(s.WorkDir, s.GlobalConfigDir)
	if err != nil || loaded == nil || !loaded.HasCustom() {
		return
	}
	_, _ = io.WriteString(w, theme.SanitizeThemeCSS(loaded.RawCSS))
}

// ---------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------

type statusResponse struct {
	Version         string                 `json:"version"`
	Provider        string                 `json:"provider"`
	Model           string                 `json:"model"`
	Effort          string                 `json:"effort,omitempty"`
	WorkDir         string                 `json:"work_dir"`
	SessionID       string                 `json:"session_id"`
	Permission      string                 `json:"permission"`
	Running         bool                   `json:"running"`
	ContextTokens   int                    `json:"context_tokens"`
	ContextWindow   int                    `json:"context_window"`
	CacheHitRate    float64                `json:"cache_hit_rate"`
	TotalCostUSD    float64                `json:"total_cost_usd"`
	TokensPerSec    float64                `json:"tokens_per_sec"`
	UptimeSec       int64                  `json:"uptime_sec"`
	Usage           provider.Usage         `json:"usage"`
	PendingApproval *approvalWire          `json:"pending_approval,omitempty"`
	PendingAsk      *askWire               `json:"pending_ask,omitempty"`
	SessionAllowAll bool                   `json:"session_allow_all,omitempty"`
	MaxSteps        int                    `json:"max_steps,omitempty"`
	Subagents       []subagent.AgentStatus `json:"subagents,omitempty"`
	Todos           []tools.TodoItem       `json:"todos,omitempty"`
	AuthEnabled     bool                   `json:"auth_enabled"`
}

func (s *Server) handleStatus(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet {
		writeError(w, http.StatusMethodNotAllowed, "method not allowed")
		return
	}
	writeJSON(w, http.StatusOK, s.status())
}

func (s *Server) status() statusResponse {
	s.mu.Lock()
	provName := "deepseek"
	if s.Config != nil && strings.TrimSpace(s.Config.Provider) != "" {
		provName = strings.ToLower(strings.TrimSpace(s.Config.Provider))
	}
	resp := statusResponse{
		Version:       s.Version,
		Provider:      provName,
		Model:         s.model,
		Effort:        s.effort,
		WorkDir:       s.WorkDir,
		Permission:    s.permissionMode(),
		Running:       s.running,
		ContextTokens: s.contextTokens,
		CacheHitRate:  s.cacheHit,
		TotalCostUSD:  s.totalCost,
		TokensPerSec:  s.tokensPerSec,
		UptimeSec:     int64(time.Since(s.startedAt).Seconds()),
		Usage:         s.usage,
		AuthEnabled:   s.auth != nil && s.auth.Enabled(),
	}
	if s.pending != nil {
		pending := *s.pending
		resp.PendingApproval = &pending
	}
	if s.pendingAsk != nil {
		ask := *s.pendingAsk
		resp.PendingAsk = &ask
	}
	resp.SessionAllowAll = s.sessionAllowAll
	if s.Config != nil {
		resp.MaxSteps = s.Config.MaxSteps
	}
	model := s.model
	session := s.Session
	agent := s.Agent
	s.mu.Unlock()

	if s.Subagents != nil {
		resp.Subagents = s.Subagents.List()
	}
	if s.Todos != nil {
		resp.Todos = s.Todos.Items()
	}

	if session != nil {
		resp.SessionID = session.ID()
	} else if agent != nil && agent.Session != nil {
		resp.SessionID = agent.Session.ID()
	}
	resp.ContextWindow = s.contextWindow(model)
	return resp
}

func (s *Server) permissionMode() string {
	if s.Permissions != nil {
		return s.Permissions.Mode().String()
	}
	if s.Config != nil && strings.TrimSpace(s.Config.PermissionMode) != "" {
		return s.Config.PermissionMode
	}
	return string(permission.DefaultMode)
}

func (s *Server) contextWindow(model string) int {
	s.providerMu.RLock()
	var prov *provider.Provider
	if s.Agent != nil {
		prov = &s.Agent.Provider
	}
	var caps provider.ModelCapabilities
	if prov != nil && *prov != nil {
		caps = (*prov).ModelInfo(model)
	}
	s.providerMu.RUnlock()
	if caps.ContextWindow > 0 {
		return caps.ContextWindow
	}
	s.mu.Lock()
	if s.Config != nil {
		if p, ok := s.Config.Pricing[model]; ok && p.ContextWindow > 0 {
			s.mu.Unlock()
			return p.ContextWindow
		}
	}
	s.mu.Unlock()
	return provider.DefaultContextWindow
}

// ---------------------------------------------------------------------------
// History
// ---------------------------------------------------------------------------

type toolCallView struct {
	ID        string          `json:"id"`
	Name      string          `json:"name"`
	Arguments json.RawMessage `json:"arguments,omitempty"`
}

type messageView struct {
	Role       string         `json:"role"`
	Text       string         `json:"text,omitempty"`
	Reasoning  string         `json:"reasoning,omitempty"`
	ToolCalls  []toolCallView `json:"tool_calls,omitempty"`
	ToolCallID string         `json:"tool_call_id,omitempty"`
	Name       string         `json:"name,omitempty"`
	External   bool           `json:"external,omitempty"`
}

type historyResponse struct {
	SessionID string        `json:"session_id"`
	Messages  []messageView `json:"messages"`
}

func (s *Server) handleHistory(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet {
		writeError(w, http.StatusMethodNotAllowed, "method not allowed")
		return
	}
	msgs, flags := s.history()
	views := make([]messageView, 0, len(msgs))
	for i, msg := range msgs {
		view := messageView{
			Role:       string(msg.Role),
			Text:       messageText(msg),
			Reasoning:  msg.ReasoningContent,
			ToolCallID: msg.ToolCallID,
			Name:       msg.Name,
		}
		if i < len(flags) {
			view.External = flags[i]
		}
		for _, call := range msg.ToolCalls {
			view.ToolCalls = append(view.ToolCalls, toolCallView{
				ID:        call.ID,
				Name:      call.Function.Name,
				Arguments: json.RawMessage(call.Function.Arguments),
			})
		}
		views = append(views, view)
	}
	resp := historyResponse{Messages: views}
	s.mu.Lock()
	session := s.Session
	s.mu.Unlock()
	if session != nil {
		resp.SessionID = session.ID()
	}
	writeJSON(w, http.StatusOK, resp)
}

// history returns the persisted conversation. It deliberately reads from the
// session (whose lock is short) rather than Agent.History, which would block
// for the full duration of a running turn.
func (s *Server) history() ([]provider.Message, []bool) {
	s.mu.Lock()
	session := s.Session
	agent := s.Agent
	s.mu.Unlock()
	if session != nil {
		return session.ReplayMessagesWithFlags()
	}
	if agent != nil {
		return agent.History(), nil
	}
	return nil, nil
}

func messageText(msg provider.Message) string {
	if len(msg.Parts) == 0 {
		return msg.Content
	}
	var b strings.Builder
	for _, part := range msg.Parts {
		if part.Text != "" {
			if b.Len() > 0 {
				b.WriteString("\n\n")
			}
			b.WriteString(part.Text)
		}
	}
	return b.String()
}

// ---------------------------------------------------------------------------
// Server-Sent Events
// ---------------------------------------------------------------------------

func (s *Server) handleEvents(w http.ResponseWriter, r *http.Request) {
	flusher, ok := w.(http.Flusher)
	if !ok {
		writeError(w, http.StatusInternalServerError, "streaming unsupported")
		return
	}
	header := w.Header()
	header.Set("Content-Type", "text/event-stream")
	header.Set("Cache-Control", "no-cache")
	header.Set("Connection", "keep-alive")
	header.Set("X-Accel-Buffering", "no")
	w.WriteHeader(http.StatusOK)
	flusher.Flush()

	ch := make(chan sseFrame, 256)
	client := &sseClient{ch: ch, token: sessionToken(r), done: make(chan struct{})}
	s.mu.Lock()
	s.clients[client] = struct{}{}
	s.mu.Unlock()
	defer func() {
		s.mu.Lock()
		delete(s.clients, client)
		if !client.closed {
			client.closed = true
			close(client.done)
		}
		s.mu.Unlock()
	}()

	ticker := time.NewTicker(sseKeepAlive)
	defer ticker.Stop()

	for {
		select {
		case frame := <-ch:
			if err := writeSSE(w, frame); err != nil {
				return
			}
			flusher.Flush()
		case <-ticker.C:
			// Drop streams whose session token has expired or been revoked.
			if s.auth != nil && s.auth.Enabled() && !s.auth.valid(client.token) {
				return
			}
			if _, err := io.WriteString(w, ": ping\n\n"); err != nil {
				return
			}
			flusher.Flush()
		case <-client.done:
			return
		case <-r.Context().Done():
			return
		case <-s.ctx.Done():
			return
		}
	}
}

// closeSSEForToken asks every event stream bound to token to shut down.
func (s *Server) closeSSEForToken(token string) {
	if token == "" {
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	for client := range s.clients {
		if client.token != token || client.closed {
			continue
		}
		client.closed = true
		close(client.done)
	}
}

func writeSSE(w io.Writer, frame sseFrame) error {
	if _, err := fmt.Fprintf(w, "event: %s\n", frame.event); err != nil {
		return err
	}
	if _, err := fmt.Fprintf(w, "data: %s\n\n", frame.data); err != nil {
		return err
	}
	return nil
}

// broadcast fans a frame out to every connected browser. Slow clients drop
// frames instead of blocking the agent loop.
func (s *Server) broadcast(event string, payload any) {
	data, err := json.Marshal(payload)
	if err != nil {
		return
	}
	frame := sseFrame{event: event, data: data}
	s.mu.Lock()
	defer s.mu.Unlock()
	for client := range s.clients {
		if client.closed {
			continue
		}
		select {
		case client.ch <- frame:
		default:
		}
	}
}

// onEvent is installed as Agent.OnEvent. It updates the status counters and
// forwards the event to every browser.
func (s *Server) onEvent(ev agent.Event) {
	s.mu.Lock()
	switch ev.Type {
	case agent.EventUsage:
		if ev.Usage != nil {
			s.usage = addUsage(s.usage, *ev.Usage)
		}
		s.totalCost = ev.TotalCostUSD
		s.cacheHit = ev.CacheHitRate
		if ev.ContextTokens > 0 {
			s.contextTokens = ev.ContextTokens
		}
		if ev.TokensPerSec > 0 {
			s.tokensPerSec = ev.TokensPerSec
		}
	case agent.EventTurnEnd:
		s.totalCost = ev.TotalCostUSD
		s.cacheHit = ev.CacheHitRate
		if ev.ContextTokens > 0 {
			s.contextTokens = ev.ContextTokens
		}
		if ev.TokensPerSec > 0 {
			s.tokensPerSec = ev.TokensPerSec
		}
	case agent.EventCompact:
		s.cacheHit = 0
		if ev.ContextTokens > 0 {
			s.contextTokens = ev.ContextTokens
		}
	}
	s.mu.Unlock()
	s.broadcast(string(ev.Type), ev)
}

// ---------------------------------------------------------------------------
// Prompt, steer, cancel
// ---------------------------------------------------------------------------

type promptRequest struct {
	Text   string   `json:"text"`
	Images []string `json:"images,omitempty"` // optional data:image/...;base64,... URLs
	Mode   string   `json:"mode,omitempty"`   // "queue" (default while running) or "steer"
}

func (s *Server) queuedTextsLocked() []string {
	if len(s.queued) == 0 {
		return nil
	}
	out := make([]string, len(s.queued))
	for i, q := range s.queued {
		out[i] = q.text
	}
	return out
}

func (s *Server) broadcastQueue(items []string) {
	if items == nil {
		items = []string{}
	}
	s.broadcast("queue_update", map[string]any{
		"queued": items,
	})
}

// startTurnLocked starts a turn for text/attachments. Caller must hold s.mu.
func (s *Server) startTurnLocked(text string, attachments []provider.ContentPart) {
	ctx, cancel := context.WithCancel(s.ctx)
	s.running = true
	s.turnAutoApprove = false
	s.holdQueue = false
	s.cancelTurn = cancel

	go func() {
		defer cancel()
		_, err := s.Agent.RunTurn(ctx, text, attachments)
		cancelled := errors.Is(err, context.Canceled) || errors.Is(err, context.DeadlineExceeded)
		s.mu.Lock()
		s.running = false
		s.turnAutoApprove = false
		s.cancelTurn = nil
		if s.holdQueue {
			s.holdQueue = false
			s.mu.Unlock()
			return
		}
		if !cancelled && len(s.queued) > 0 {
			next := s.queued[0]
			s.queued = s.queued[1:]
			remaining := s.queuedTextsLocked()
			s.startTurnLocked(next.text, next.attachments)
			s.mu.Unlock()
			s.broadcastQueue(remaining)
			return
		}
		s.mu.Unlock()
	}()
}

func (s *Server) handlePrompt(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		writeError(w, http.StatusMethodNotAllowed, "method not allowed")
		return
	}
	var req promptRequest
	// Pasted screenshots arrive as base64 data URLs; allow up to 20 MiB so a
	// normal screenshot is not rejected, while other endpoints stay at 1 MiB.
	if err := decodeJSONLimit(r, &req, 20<<20); err != nil {
		writeError(w, http.StatusBadRequest, "invalid JSON body")
		return
	}
	text := strings.TrimSpace(req.Text)
	if text == "" && len(req.Images) == 0 {
		writeError(w, http.StatusBadRequest, "text is required")
		return
	}
	if s.Agent == nil {
		writeError(w, http.StatusServiceUnavailable, "agent is not available")
		return
	}

	var attachments []provider.ContentPart
	for _, imgURL := range req.Images {
		imgURL = strings.TrimSpace(imgURL)
		if imgURL == "" {
			continue
		}
		attachments = append(attachments, provider.ContentPart{
			Type:     "image_url",
			ImageURL: &provider.ImageURL{URL: imgURL},
		})
	}

	mode := strings.ToLower(strings.TrimSpace(req.Mode))
	s.mu.Lock()
	if s.busy {
		s.mu.Unlock()
		writeError(w, http.StatusConflict, "another operation is in progress")
		return
	}
	if s.running {
		if mode == "steer" {
			s.mu.Unlock()
			if !s.Agent.Steer(text) {
				writeError(w, http.StatusBadRequest, "could not steer the active turn")
				return
			}
			writeJSON(w, http.StatusOK, map[string]any{"steered": true})
			return
		}
		s.queued = append(s.queued, queuedPrompt{text: text, attachments: attachments})
		queued := s.queuedTextsLocked()
		s.mu.Unlock()
		s.broadcastQueue(queued)
		writeJSON(w, http.StatusOK, map[string]any{"queued": true, "items": queued})
		return
	}
	s.startTurnLocked(text, attachments)
	s.mu.Unlock()

	writeJSON(w, http.StatusOK, map[string]any{"started": true})
}

func (s *Server) handleSteer(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		writeError(w, http.StatusMethodNotAllowed, "method not allowed")
		return
	}
	if s.Agent == nil {
		writeError(w, http.StatusServiceUnavailable, "agent is not available")
		return
	}
	var req struct {
		Text string `json:"text"`
	}
	_ = decodeJSON(r, &req)
	text := strings.TrimSpace(req.Text)

	s.mu.Lock()
	if text == "" {
		if len(s.queued) == 0 {
			s.mu.Unlock()
			writeError(w, http.StatusBadRequest, "nothing to steer (type a message or queue one first)")
			return
		}
		next := s.queued[0]
		s.queued = s.queued[1:]
		remaining := s.queuedTextsLocked()
		if !s.running {
			if s.busy {
				s.queued = append([]queuedPrompt{next}, s.queued...)
				s.mu.Unlock()
				writeError(w, http.StatusConflict, "another operation is in progress")
				return
			}
			s.startTurnLocked(next.text, next.attachments)
			s.mu.Unlock()
			s.broadcastQueue(remaining)
			writeJSON(w, http.StatusOK, map[string]any{"started": true, "text": next.text})
			return
		}
		s.mu.Unlock()
		s.broadcastQueue(remaining)
		if !s.Agent.Steer(next.text) {
			writeError(w, http.StatusBadRequest, "could not steer the active turn")
			return
		}
		writeJSON(w, http.StatusOK, map[string]any{"steered": true, "text": next.text})
		return
	}
	if !s.running {
		if s.busy {
			s.mu.Unlock()
			writeError(w, http.StatusConflict, "another operation is in progress")
			return
		}
		s.startTurnLocked(text, nil)
		s.mu.Unlock()
		writeJSON(w, http.StatusOK, map[string]any{"started": true, "text": text})
		return
	}
	s.mu.Unlock()
	if !s.Agent.Steer(text) {
		writeError(w, http.StatusBadRequest, "could not steer the active turn")
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"steered": true, "text": text})
}

func (s *Server) handleQueue(w http.ResponseWriter, r *http.Request) {
	if r.Method == http.MethodGet {
		s.mu.Lock()
		items := s.queuedTextsLocked()
		s.mu.Unlock()
		writeJSON(w, http.StatusOK, map[string]any{"queued": items})
		return
	}
	if r.Method != http.MethodPost {
		writeError(w, http.StatusMethodNotAllowed, "method not allowed")
		return
	}
	var req struct {
		Action string `json:"action"`
	}
	if err := decodeJSON(r, &req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid JSON body")
		return
	}
	switch strings.ToLower(strings.TrimSpace(req.Action)) {
	case "clear":
		s.mu.Lock()
		n := len(s.queued)
		s.queued = nil
		s.holdQueue = false
		s.mu.Unlock()
		s.broadcastQueue(nil)
		writeJSON(w, http.StatusOK, map[string]any{"cleared": n, "queued": []string{}})
	case "run":
		if s.Agent == nil {
			writeError(w, http.StatusServiceUnavailable, "agent is not available")
			return
		}
		s.mu.Lock()
		if s.running || s.busy || len(s.queued) == 0 {
			items := s.queuedTextsLocked()
			s.mu.Unlock()
			writeJSON(w, http.StatusOK, map[string]any{"started": false, "queued": items})
			return
		}
		next := s.queued[0]
		s.queued = s.queued[1:]
		items := s.queuedTextsLocked()
		s.startTurnLocked(next.text, next.attachments)
		s.mu.Unlock()
		s.broadcastQueue(items)
		writeJSON(w, http.StatusOK, map[string]any{"started": true, "text": next.text, "queued": items})
	default:
		writeError(w, http.StatusBadRequest, "action must be 'clear' or 'run'")
	}
}

func (s *Server) handleCancel(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		writeError(w, http.StatusMethodNotAllowed, "method not allowed")
		return
	}
	s.mu.Lock()
	cancel := s.cancelTurn
	running := s.running
	if len(s.queued) > 0 {
		s.holdQueue = true
	}
	s.mu.Unlock()
	if !running || cancel == nil {
		writeError(w, http.StatusConflict, "no active turn to cancel")
		return
	}
	cancel()
	writeJSON(w, http.StatusOK, map[string]any{"cancelled": true})
}

// ---------------------------------------------------------------------------
// Approvals
// ---------------------------------------------------------------------------

// addApprovalLocked registers a pending approval and makes it the visible
// "next" request. Caller must hold s.mu.
func (s *Server) addApprovalLocked(p *pendingApproval) {
	s.approvals[p.wire.ID] = p
	s.approvalOrder = append(s.approvalOrder, p.wire.ID)
	s.refreshPendingApprovalLocked()
}

// removeApprovalLocked deletes an approval by id and recomputes the visible
// pending request. Caller must hold s.mu.
func (s *Server) removeApprovalLocked(id string) *pendingApproval {
	p := s.approvals[id]
	if p == nil {
		return nil
	}
	delete(s.approvals, id)
	for i, queued := range s.approvalOrder {
		if queued == id {
			s.approvalOrder = append(s.approvalOrder[:i], s.approvalOrder[i+1:]...)
			break
		}
	}
	s.refreshPendingApprovalLocked()
	return p
}

// refreshPendingApprovalLocked surfaces the oldest live approval. Caller must
// hold s.mu.
func (s *Server) refreshPendingApprovalLocked() {
	s.pending = nil
	for _, id := range s.approvalOrder {
		if p := s.approvals[id]; p != nil {
			wire := p.wire
			s.pending = &wire
			return
		}
	}
}

// onApprove is installed as Agent.OnApprove. It publishes the request to the
// browser and blocks until the user answers, the turn is cancelled, or the
// server shuts down.
func (s *Server) onApprove(ctx context.Context, req agent.ApprovalRequest) (bool, error) {
	s.mu.Lock()
	if s.sessionAllowAll || s.turnAutoApprove {
		s.mu.Unlock()
		return true, nil
	}
	s.mu.Unlock()

	wire := approvalWire{
		ID:        newRequestID(),
		ToolName:  req.ToolName,
		Args:      req.Args,
		Reason:    req.Reason,
		Path:      req.Path,
		Command:   req.Command,
		Diff:      req.Diff,
		IsWeb:     req.IsWeb,
		ReadOnly:  req.ReadOnly,
		SessionID: req.SessionID,
	}
	pending := &pendingApproval{wire: wire, ch: make(chan approvalDecision, 1)}

	s.mu.Lock()
	if s.sessionAllowAll || s.turnAutoApprove {
		s.mu.Unlock()
		return true, nil
	}
	s.addApprovalLocked(pending)
	s.mu.Unlock()

	s.broadcast("approval_request", wire)

	defer func() {
		s.mu.Lock()
		s.removeApprovalLocked(wire.ID)
		s.mu.Unlock()
	}()

	select {
	case decision := <-pending.ch:
		return decision.allow, nil
	case <-ctx.Done():
		return false, ctx.Err()
	case <-s.ctx.Done():
		return false, s.ctx.Err()
	}
}

type approveRequest struct {
	ID       string `json:"id"`
	Decision string `json:"decision"`
}

func (s *Server) handleApprove(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		writeError(w, http.StatusMethodNotAllowed, "method not allowed")
		return
	}
	var req approveRequest
	if err := decodeJSON(r, &req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid JSON body")
		return
	}
	decision := strings.ToLower(strings.TrimSpace(req.Decision))
	var allow bool
	switch decision {
	case "allow":
		allow = true
	case "allow_turn":
		allow = true
	case "allow_session":
		allow = true
	case "deny":
		allow = false
	default:
		writeError(w, http.StatusBadRequest, "decision must be allow, allow_turn, allow_session or deny")
		return
	}

	s.mu.Lock()
	pending := s.approvals[strings.TrimSpace(req.ID)]
	if pending == nil {
		// Check before mutating any approval state: an unknown id must not
		// turn on auto-approval or strand live requests.
		s.mu.Unlock()
		writeError(w, http.StatusNotFound, "no pending approval with that id")
		return
	}
	if decision == "allow_turn" {
		s.turnAutoApprove = true
	} else if decision == "allow_session" {
		s.sessionAllowAll = true
	}
	s.removeApprovalLocked(pending.wire.ID)
	var alsoResolve []*pendingApproval
	if decision == "allow_turn" || decision == "allow_session" {
		for _, id := range append([]string(nil), s.approvalOrder...) {
			if p := s.approvals[id]; p != nil {
				alsoResolve = append(alsoResolve, p)
				delete(s.approvals, id)
			}
		}
		s.approvalOrder = nil
		s.refreshPendingApprovalLocked()
	}
	s.mu.Unlock()

	select {
	case pending.ch <- approvalDecision{allow: allow, decision: decision}:
	default:
	}
	s.broadcast("approval_resolved", map[string]any{
		"id":       pending.wire.ID,
		"decision": decision,
		"allow":    allow,
	})
	for _, extra := range alsoResolve {
		select {
		case extra.ch <- approvalDecision{allow: true, decision: decision}:
		default:
		}
		s.broadcast("approval_resolved", map[string]any{
			"id":       extra.wire.ID,
			"decision": decision,
			"allow":    true,
		})
	}
	// Surface the next queued approval (concurrent parent/sub-agent requests)
	// so the browser can immediately render it instead of waiting for a poll.
	s.mu.Lock()
	var next *approvalWire
	if s.pending != nil {
		wire := *s.pending
		next = &wire
	}
	s.mu.Unlock()
	if next != nil {
		s.broadcast("approval_request", *next)
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"ok":                true,
		"decision":          decision,
		"session_allow_all": decision == "allow_session",
	})
}

// onSubagentApprove routes sub-agent tool approval requests through the same
// browser approval card and turn/session auto-approval state as the main agent.
func (s *Server) onSubagentApprove(ctx context.Context, req subagent.ApprovalRequest) (bool, error) {
	label := req.ToolName
	if req.AgentType != "" {
		label = fmt.Sprintf("[%s:%s] %s", req.AgentType, req.AgentID, req.ToolName)
	} else if req.AgentID != "" {
		label = fmt.Sprintf("[sub-agent %s] %s", req.AgentID, req.ToolName)
	}
	reason := req.Reason
	if req.TaskDescription != "" {
		if reason != "" {
			reason = req.TaskDescription + " — " + reason
		} else {
			reason = req.TaskDescription
		}
	}
	return s.onApprove(ctx, agent.ApprovalRequest{
		ToolName: label,
		Command:  req.Detail,
		Diff:     req.DiffPreview,
		Reason:   reason,
	})
}

// onAskUser publishes an interactive ask_user prompt to the browser and blocks
// until the user answers or the turn is cancelled.
func (s *Server) onAskUser(ctx context.Context, question string, options []string) (string, error) {
	wire := askWire{
		ID:       newRequestID(),
		Question: question,
		Options:  options,
	}
	pending := &pendingAsk{wire: wire, ch: make(chan string, 1)}

	s.mu.Lock()
	s.asks[wire.ID] = pending
	s.pendingAsk = &wire
	s.mu.Unlock()

	s.broadcast("ask_user", wire)

	defer func() {
		s.mu.Lock()
		delete(s.asks, wire.ID)
		if s.pendingAsk != nil && s.pendingAsk.ID == wire.ID {
			s.pendingAsk = nil
		}
		s.mu.Unlock()
	}()

	select {
	case ans := <-pending.ch:
		return ans, nil
	case <-ctx.Done():
		return "", ctx.Err()
	case <-s.ctx.Done():
		return "", s.ctx.Err()
	}
}

// ---------------------------------------------------------------------------
// Model and effort
// ---------------------------------------------------------------------------

type modelRequest struct {
	Model  string  `json:"model"`
	Effort *string `json:"effort"`
}

var validEfforts = map[string]bool{"none": true, "low": true, "high": true, "max": true}

func (s *Server) handleModel(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		writeError(w, http.StatusMethodNotAllowed, "method not allowed")
		return
	}
	var req modelRequest
	if err := decodeJSON(r, &req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid JSON body")
		return
	}
	model := strings.TrimSpace(req.Model)
	effort := ""
	if req.Effort != nil {
		effort = strings.ToLower(strings.TrimSpace(*req.Effort))
		if effort != "" && !validEfforts[effort] {
			writeError(w, http.StatusBadRequest, "effort must be one of none, low, high, max")
			return
		}
	}
	if model == "" && req.Effort == nil {
		writeError(w, http.StatusBadRequest, "model or effort is required")
		return
	}

	if s.Agent == nil {
		writeError(w, http.StatusServiceUnavailable, "agent is not available")
		return
	}
	if !s.beginBusy() {
		writeError(w, http.StatusConflict, "cannot change model while a turn is running")
		return
	}
	defer s.endBusy()

	// Agent setters take their own locks and are safe to call without s.mu.
	if model != "" {
		s.Agent.SetModel(model)
	}
	if req.Effort != nil {
		s.Agent.SetReasoningEffort(effort)
	}

	s.mu.Lock()
	if model != "" {
		s.model = model
	}
	if req.Effort != nil {
		s.effort = effort
	}
	s.mu.Unlock()

	writeJSON(w, http.StatusOK, s.status())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

func addUsage(a, b provider.Usage) provider.Usage {
	return provider.Usage{
		PromptTokens:          a.PromptTokens + b.PromptTokens,
		CompletionTokens:      a.CompletionTokens + b.CompletionTokens,
		TotalTokens:           a.TotalTokens + b.TotalTokens,
		PromptCacheHitTokens:  a.PromptCacheHitTokens + b.PromptCacheHitTokens,
		PromptCacheMissTokens: a.PromptCacheMissTokens + b.PromptCacheMissTokens,
		ReasoningTokens:       a.ReasoningTokens + b.ReasoningTokens,
	}
}

func cacheHitRate(u provider.Usage) float64 {
	total := u.PromptCacheHitTokens + u.PromptCacheMissTokens
	if total <= 0 {
		total = u.PromptTokens
	}
	if total <= 0 {
		return 0
	}
	return float64(u.PromptCacheHitTokens) / float64(total)
}

// ---------------------------------------------------------------------------
// Permission & Compaction
// ---------------------------------------------------------------------------

type permissionRequest struct {
	Mode string `json:"mode"`
}

func (s *Server) handlePermission(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		writeError(w, http.StatusMethodNotAllowed, "method not allowed")
		return
	}
	var req permissionRequest
	if err := decodeJSON(r, &req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid JSON body")
		return
	}
	mode, err := permission.ParseMode(strings.TrimSpace(req.Mode))
	if err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	if !s.beginBusy() {
		writeError(w, http.StatusConflict, "cannot change permission mode while a turn is running")
		return
	}
	defer s.endBusy()

	s.mu.Lock()
	var nextEval *permission.Evaluator
	if s.Permissions != nil {
		policy := s.Permissions.Policy()
		policy.Mode = mode
		nextEval = permission.New(policy)
	} else {
		nextEval = permission.New(permission.Policy{Mode: mode, WorkDir: s.WorkDir})
	}
	s.Permissions = nextEval
	if s.Config != nil {
		s.Config.PermissionMode = mode.String()
	}
	if mode == permission.ModeAsk || mode == permission.ModePlan {
		s.sessionAllowAll = false
	}
	s.mu.Unlock()

	if s.Agent != nil {
		s.Agent.SetPermission(nextEval)
	}
	// Keep sub-agents in sync so newly spawned agents inherit the mode change.
	if s.Subagents != nil {
		s.Subagents.SetPermission(nextEval)
	}
	writeJSON(w, http.StatusOK, s.status())
}

type compactRequest struct {
	Instructions string `json:"instructions,omitempty"`
}

func (s *Server) handleCompact(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		writeError(w, http.StatusMethodNotAllowed, "method not allowed")
		return
	}
	if s.Agent == nil {
		writeError(w, http.StatusServiceUnavailable, "agent is not available")
		return
	}
	var req compactRequest
	_ = decodeJSON(r, &req)
	// Compaction is a turn-like exclusive operation: claim running atomically
	// so concurrent prompts see it and queue instead of racing us.
	if !s.beginExclusiveTurn() {
		writeError(w, http.StatusConflict, "cannot compact while a turn is running")
		return
	}
	// Never call into the agent while holding s.mu.
	res, err := s.Agent.Compact(r.Context(), req.Instructions)
	s.endExclusiveTurn()
	if err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"compacted": true, "result": res, "status": s.status()})
}
