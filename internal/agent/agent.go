// Package agent implements tern's model-agnostic agent loop.
//
// The loop is deliberately small and explicit: it builds a stable request
// prefix (system prompt + tool definitions + append-only history), streams a
// response, runs tool calls under the permission engine, checkpoints file
// mutations, and persists every message to the session transcript. Context
// compaction keeps long sessions inside the model window while remaining
// reversible on disk.
package agent

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"time"

	"github.com/tern-agent/tern/internal/checkpoint"
	"github.com/tern-agent/tern/internal/config"
	terncontext "github.com/tern-agent/tern/internal/context"
	"github.com/tern-agent/tern/internal/ext"
	"github.com/tern-agent/tern/internal/permission"
	"github.com/tern-agent/tern/internal/provider"
	"github.com/tern-agent/tern/internal/session"
	"github.com/tern-agent/tern/internal/tools"
)

// maxToolCallIndex bounds provider-supplied tool-call indices. A real turn is
// never close to this many concurrent calls; the limit only protects against
// malformed or hostile streams.
const maxToolCallIndex = 1024

// StopReason explains why a turn ended.
type StopReason string

// Turn stop reasons.
const (
	StopComplete  StopReason = "complete"
	StopMaxSteps  StopReason = "max_steps"
	StopBudget    StopReason = "budget"
	StopCancelled StopReason = "cancelled"
	StopError     StopReason = "error"
)

// ApprovalRequest describes a tool call that needs explicit user approval.
type ApprovalRequest struct {
	ToolName  string          `json:"tool_name"`
	Args      json.RawMessage `json:"args,omitempty"`
	Reason    string          `json:"reason,omitempty"`
	Path      string          `json:"path,omitempty"`
	Command   string          `json:"command,omitempty"`
	Diff      string          `json:"diff,omitempty"`
	IsWeb     bool            `json:"is_web,omitempty"`
	ReadOnly  bool            `json:"read_only,omitempty"`
	SessionID string          `json:"session_id,omitempty"`
	Turn      int             `json:"turn,omitempty"`
	Step      int             `json:"step,omitempty"`
}

// TurnResult summarizes a completed RunTurn call.
type TurnResult struct {
	Turn          int            `json:"turn"`
	Text          string         `json:"text,omitempty"`
	Reasoning     string         `json:"reasoning,omitempty"`
	Steps         int            `json:"steps"`
	ToolCalls     int            `json:"tool_calls"`
	Usage         provider.Usage `json:"usage"`
	CostUSD       float64        `json:"cost_usd"`
	TotalUsage    provider.Usage `json:"total_usage"`
	TotalCostUSD  float64        `json:"total_cost_usd"`
	CacheHitRate  float64        `json:"cache_hit_rate"`
	ContextTokens int            `json:"context_tokens,omitempty"`
	Compacted     bool           `json:"compacted,omitempty"`
	StopReason    StopReason     `json:"stop_reason"`
	DurationMs    int64          `json:"duration_ms,omitempty"`
	TokensPerSec  float64        `json:"tokens_per_sec,omitempty"`

	// streamDuration accumulates provider stream time for this turn. It is
	// unexported because DurationMs is the serialized representation.
	streamDuration time.Duration
	// textDuration and textTokens accumulate only the assistant answer-text
	// phase across steps. Reasoning time and tool execution time are excluded
	// so TokensPerSec reflects answer-writing speed.
	textDuration time.Duration
	textTokens   int
}

// Options configures a new Agent. All fields are optional except Provider.
type Options struct {
	Config       *config.Config
	Provider     provider.Provider
	Registry     *tools.Registry
	Permissions  *permission.Evaluator
	Checkpoints  *checkpoint.Store
	Session      *session.Session
	Hooks        *ext.Runner
	Todos        *tools.TodoStore
	WorkDir      string
	SystemPrompt string
	OutputCap    int
	OnEvent      func(Event)
	OnApprove    func(ctx context.Context, req ApprovalRequest) (bool, error)
	OnAskUser    func(ctx context.Context, question string, opts []string) (string, error)
}

// Agent is the core agent loop. Configure it directly or with New.
type Agent struct {
	Config       *config.Config
	Provider     provider.Provider
	Registry     *tools.Registry
	Permissions  *permission.Evaluator
	Checkpoints  *checkpoint.Store
	Session      *session.Session
	Hooks        *ext.Runner
	Todos        *tools.TodoStore
	WorkDir      string
	SystemPrompt string
	OutputCap    int
	OnEvent      func(Event)
	OnApprove    func(ctx context.Context, req ApprovalRequest) (bool, error)
	OnAskUser    func(ctx context.Context, question string, opts []string) (string, error)

	// runMu serializes whole turns and compaction. Configuration and read
	// state use their own locks below so callers never block behind a running
	// turn (in particular, never behind an interactive approval prompt).
	runMu sync.Mutex

	// cfgMu guards configuration fields (Config, Provider, Permissions) that
	// may be changed while a turn is running.
	cfgMu sync.RWMutex
	// stateMu guards mutable conversation state that readers such as
	// ContextTokens and History may inspect concurrently with a turn.
	stateMu sync.RWMutex

	// steerMu guards pendingSteers and stepCancel so Steer can be called
	// concurrently from any goroutine while RunTurn holds runMu, immediately
	// interrupting the active stream or tool batch.
	steerMu       sync.Mutex
	pendingSteers []string
	stepCancel    context.CancelFunc

	initOnce    sync.Once
	initialized bool
	// defaultPrompt records that SystemPrompt came from tern's built-in
	// default rather than from the caller. Only then is model-specific
	// guidance appended, so custom prompts are never altered.
	defaultPrompt bool
	history       []provider.Message
	turn          int
	// firstUserSent records whether initial dynamic context (environment,
	// project instructions) has already been prepended to a user message in
	// the active session.
	firstUserSent bool

	totalUsage provider.Usage
	totalCost  float64

	lastPrefixHash       string
	lastSystemToolsHash  string
	lastReqMessages      []provider.Message
	lastPromptTokens     int
	lastCompletionTokens int
	lastReasoningTokens  int
	pendingContextChars  int
	inTurn               bool

	// promptMu guards the cached default system prompt. It only changes when
	// the model changes, so the prefix stays byte-identical within a session.
	promptMu    sync.RWMutex
	promptReady bool
	promptText  string
}

// New creates an agent and loads any existing session history.
func New(opts Options) *Agent {
	a := &Agent{
		Config:       opts.Config,
		Provider:     opts.Provider,
		Registry:     opts.Registry,
		Permissions:  opts.Permissions,
		Checkpoints:  opts.Checkpoints,
		Session:      opts.Session,
		Hooks:        opts.Hooks,
		Todos:        opts.Todos,
		WorkDir:      opts.WorkDir,
		SystemPrompt: opts.SystemPrompt,
		OutputCap:    opts.OutputCap,
		OnEvent:      opts.OnEvent,
		OnApprove:    opts.OnApprove,
		OnAskUser:    opts.OnAskUser,
	}
	a.ensureInit()
	return a
}

// ensureInit fills defaults and restores history from the session. It is
// idempotent and safe to call concurrently; initialization itself only runs
// once.
func (a *Agent) ensureInit() {
	a.initOnce.Do(a.init)
}

func (a *Agent) init() {
	a.initialized = true

	if a.Config == nil {
		a.Config = config.Default()
	}
	if a.Registry == nil {
		a.Registry = tools.NewEmptyRegistry()
	}
	if strings.TrimSpace(a.WorkDir) == "" {
		if wd, err := os.Getwd(); err == nil {
			a.WorkDir = wd
		}
	}
	if abs, err := filepath.Abs(a.WorkDir); err == nil {
		a.WorkDir = abs
	}
	if a.OutputCap <= 0 {
		a.OutputCap = tools.DefaultOutputCap
	}
	if a.SystemPrompt == "" {
		a.SystemPrompt = SystemPrompt
		a.defaultPrompt = true
	}
	a.refreshDefaultPrompt()

	if a.Todos == nil {
		if t, ok := a.Registry.Get(tools.ToolTodo); ok {
			if tt, ok := t.(*tools.TodoTool); ok {
				a.Todos = tt.Store()
			}
		}
	}
	if a.Todos == nil {
		a.Todos = tools.NewTodoStore()
	}
	// Keep the todo tool and the agent's view of the todo list in sync.
	if t, ok := a.Registry.Get(tools.ToolTodo); ok {
		if tt, ok := t.(*tools.TodoTool); !ok || tt.Store() != a.Todos {
			a.Registry.Register(tools.NewTodoToolWithStore(a.Todos))
		}
	}

	if a.Permissions == nil {
		mode, err := permission.ParseMode(a.Config.PermissionMode)
		if err != nil {
			mode = permission.DefaultMode
		}
		webPolicy, err := permission.ParseWebPolicy(a.Config.WebPermission)
		if err != nil {
			webPolicy = permission.DefaultWebPolicy
		}
		a.Permissions = permission.New(permission.Policy{
			Mode:    mode,
			Web:     webPolicy,
			WorkDir: a.WorkDir,
		})
	}

	if a.Session != nil {
		a.history = a.Session.ReplayMessages()
		a.totalUsage, a.totalCost = a.Session.Usage()
	}
	a.turn = countUserMessages(a.history)
	a.firstUserSent = a.turn > 0
}

// TotalUsage returns cumulative token usage and estimated cost for the
// session, including compaction calls.
func (a *Agent) TotalUsage() (provider.Usage, float64) {
	a.ensureInit()
	a.stateMu.RLock()
	defer a.stateMu.RUnlock()
	return a.totalUsage, a.totalCost
}

// History returns a copy of the active history.
func (a *Agent) History() []provider.Message {
	a.ensureInit()
	a.stateMu.RLock()
	defer a.stateMu.RUnlock()
	return cloneMessages(a.history)
}

// SetModel switches the model used for subsequent provider requests.
func (a *Agent) SetModel(model string) {
	a.ensureInit()
	a.cfgMu.Lock()
	a.Config.Model = model
	a.cfgMu.Unlock()
	a.refreshDefaultPrompt()
}

// Model returns the configured model name.
func (a *Agent) Model() string {
	a.ensureInit()
	a.cfgMu.RLock()
	defer a.cfgMu.RUnlock()
	if a.Config == nil {
		return ""
	}
	return a.Config.Model
}

// SetReasoningEffort updates the reasoning effort sent with provider requests.
// An empty effort clears the setting.
func (a *Agent) SetReasoningEffort(effort string) {
	a.ensureInit()
	a.cfgMu.Lock()
	a.Config.ReasoningEffort = effort
	a.cfgMu.Unlock()
}

// ReasoningEffort returns the configured reasoning effort.
func (a *Agent) ReasoningEffort() string {
	a.ensureInit()
	a.cfgMu.RLock()
	defer a.cfgMu.RUnlock()
	return a.Config.ReasoningEffort
}

// SetPermission replaces the permission evaluator used for subsequent tool
// calls. It is safe to call while a turn is running.
func (a *Agent) SetPermission(p *permission.Evaluator) {
	a.ensureInit()
	a.cfgMu.Lock()
	a.Permissions = p
	a.cfgMu.Unlock()
}

// SetProvider replaces the model provider used for subsequent requests. A
// running turn finishes with its current provider.
func (a *Agent) SetProvider(p provider.Provider) {
	a.ensureInit()
	a.cfgMu.Lock()
	a.Provider = p
	a.cfgMu.Unlock()
}

// IsRunning reports whether a turn is currently executing.
func (a *Agent) IsRunning() bool { return a.InTurn() }

// InTurn reports whether a turn is currently executing.
func (a *Agent) InTurn() bool {
	a.ensureInit()
	a.stateMu.RLock()
	defer a.stateMu.RUnlock()
	return a.inTurn
}

// cloneMessages returns a deep-enough copy of history for callers that only
// read message fields. ToolCalls, Parts and reasoning bytes are copied so a
// concurrent append cannot mutate the returned slice's backing data.
func cloneMessages(in []provider.Message) []provider.Message {
	out := make([]provider.Message, len(in))
	copy(out, in)
	for i := range out {
		if in[i].Parts != nil {
			out[i].Parts = append([]provider.ContentPart(nil), in[i].Parts...)
		}
		if in[i].ToolCalls != nil {
			out[i].ToolCalls = append([]provider.ToolCall(nil), in[i].ToolCalls...)
		}
	}
	return out
}

// configSnapshot returns a copy of the current configuration. The maps inside
// are shared read-only with the original.
func (a *Agent) configSnapshot() config.Config {
	a.ensureInit()
	a.cfgMu.RLock()
	defer a.cfgMu.RUnlock()
	if a.Config == nil {
		return config.Config{}
	}
	return *a.Config
}

func (a *Agent) provider() provider.Provider {
	a.ensureInit()
	a.cfgMu.RLock()
	defer a.cfgMu.RUnlock()
	return a.Provider
}

func (a *Agent) permissions() *permission.Evaluator {
	a.ensureInit()
	a.cfgMu.RLock()
	defer a.cfgMu.RUnlock()
	return a.Permissions
}

// SwitchSession makes sess the active session. It replaces the in-memory
// history with the session transcript, restores cumulative usage and cost, and
// resets first-turn detection: an existing session keeps its history without
// re-prepending dynamic context, while a fresh empty session gets the initial
// context again.
func (a *Agent) SwitchSession(sess *session.Session) {
	a.runMu.Lock()
	defer a.runMu.Unlock()
	a.ensureInit()

	a.clearSteersLocked()
	a.Session = sess

	if sess == nil {
		a.stateMu.Lock()
		a.history = nil
		a.totalUsage = provider.Usage{}
		a.totalCost = 0
		a.turn = 0
		a.firstUserSent = false
		a.resetContextTrackingLocked()
		a.stateMu.Unlock()
		return
	}

	history := sess.ReplayMessages()
	totalUsage, totalCost := sess.TotalUsage()
	a.stateMu.Lock()
	a.history = history
	a.totalUsage, a.totalCost = totalUsage, totalCost
	a.turn = countUserMessages(history)
	a.firstUserSent = a.turn > 0
	a.resetContextTrackingLocked()
	a.stateMu.Unlock()
}

// Steer queues a mid-turn steering message for the active turn and immediately
// interrupts the currently running stream or tool batch so the model pivots to
// the user's new direction right away. It trims whitespace, ignores empty text,
// and is safe to call concurrently from any goroutine.
func (a *Agent) Steer(text string) bool {
	text = strings.TrimSpace(text)
	if text == "" {
		return false
	}
	a.steerMu.Lock()
	a.pendingSteers = append(a.pendingSteers, text)
	cancel := a.stepCancel
	a.steerMu.Unlock()
	if cancel != nil {
		cancel()
	}
	return true
}

func (a *Agent) setStepCancel(cancel context.CancelFunc) {
	a.steerMu.Lock()
	a.stepCancel = cancel
	a.steerMu.Unlock()
}

// PendingSteers reports how many steering messages are waiting to be drained.
func (a *Agent) PendingSteers() int {
	a.steerMu.Lock()
	defer a.steerMu.Unlock()
	return len(a.pendingSteers)
}

// ClearSteers drops any queued steering messages without injecting them.
func (a *Agent) ClearSteers() {
	a.steerMu.Lock()
	a.pendingSteers = nil
	a.steerMu.Unlock()
}

func (a *Agent) clearSteersLocked() {
	a.steerMu.Lock()
	a.pendingSteers = nil
	a.steerMu.Unlock()
}

// drainSteers atomically pops all pending steering messages and appends them to
// the transcript as one user message. History stays append-only so the cached
// request prefix before it is untouched. It reports whether anything was
// drained.
func (a *Agent) drainSteers(turn, step int) bool {
	a.steerMu.Lock()
	if len(a.pendingSteers) == 0 {
		a.steerMu.Unlock()
		return false
	}
	steers := a.pendingSteers
	a.pendingSteers = nil
	a.steerMu.Unlock()

	combined := strings.Join(steers, "\n\n")
	if err := a.appendMessage(provider.Message{Role: provider.RoleUser, Content: combined}, false); err != nil {
		a.emit(Event{Type: EventError, Turn: turn, Step: step, Message: err.Error()})
		return false
	}
	a.emit(Event{Type: EventSteer, Turn: turn, Step: step, Message: combined})
	return true
}

// RunTurn runs one full user turn: append the user message, stream model
// responses, execute tools, and persist everything.
func (a *Agent) RunTurn(ctx context.Context, userInput string, attachments []provider.ContentPart) (*TurnResult, error) {
	a.runMu.Lock()
	defer a.runMu.Unlock()
	a.ensureInit()

	if ctx == nil {
		ctx = context.Background()
	}
	providerImpl := a.provider()
	if providerImpl == nil {
		err := errors.New("agent: no provider configured")
		a.emit(Event{Type: EventError, Message: err.Error()})
		return nil, err
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}

	// Drop steers that were queued while no turn was running; they must never
	// leak into this or a later turn.
	a.clearSteersLocked()

	cfg := a.configSnapshot()

	// Validate image attachments against the model's static capabilities.
	if hasImageParts(attachments) {
		caps := providerImpl.ModelInfo(cfg.Model)
		if !caps.SupportsVision {
			err := fmt.Errorf("agent: model %q does not support image attachments (vision is disabled for this model)", cfg.Model)
			a.emit(Event{Type: EventError, Message: err.Error()})
			return nil, err
		}
	}

	a.stateMu.Lock()
	firstTurn := !a.firstUserSent
	a.turn++
	turn := a.turn
	startUsage := a.totalUsage
	startCost := a.totalCost
	a.firstUserSent = true
	a.inTurn = true
	a.stateMu.Unlock()

	text := composeUserMessage(a, userInput, attachments, firstTurn)
	userMsg := provider.Message{Role: provider.RoleUser, Content: text}
	if len(attachments) > 0 {
		parts := make([]provider.ContentPart, 0, len(attachments)+1)
		parts = append(parts, provider.ContentPart{Type: "text", Text: text})
		parts = append(parts, attachments...)
		userMsg.Parts = parts
		userMsg.Content = ""
	}
	if err := a.appendMessage(userMsg, false); err != nil {
		a.emit(Event{Type: EventError, Turn: turn, Message: err.Error()})
		return nil, err
	}

	res := &TurnResult{Turn: turn, StopReason: StopComplete}
	a.emit(Event{Type: EventTurnStart, Turn: turn, Message: "turn started"})

	maxSteps := cfg.MaxSteps
	if maxSteps <= 0 {
		maxSteps = config.DefaultMaxSteps
	}
	if perms := a.permissions(); perms != nil && perms.Mode() == permission.ModeYolo && (cfg.MaxSteps <= 0 || cfg.MaxSteps == config.DefaultMaxSteps) {
		maxSteps = 1000
	}
	steps := 0
	compacted := false
	lastAutoCompactTokens := 0
	autoCompactDisabled := false

	for {
		if err := ctx.Err(); err != nil {
			res.Compacted = compacted
			return a.finishTurn(res, turn, startUsage, startCost, StopCancelled, err)
		}
		if steps >= maxSteps {
			res.Compacted = compacted
			return a.finishTurn(res, turn, startUsage, startCost, StopMaxSteps, nil)
		}
		steps++

		// A steer that arrived while compaction ran or before the step cancel
		// hook was installed must be incorporated before building the request.
		if a.drainSteers(turn, steps) && ctx.Err() != nil {
			res.Compacted = compacted
			return a.finishTurn(res, turn, startUsage, startCost, StopCancelled, ctx.Err())
		}

		req := a.buildRequest()
		a.cacheDebug(req, steps)

		stepCtx, stepCancel := context.WithCancel(ctx)
		a.setStepCancel(stepCancel)
		sr, err := a.streamWithRetry(stepCtx, req, turn, steps)
		if err != nil {
			a.setStepCancel(nil)
			stepCancel()
			// If Steer() interrupted the stream while the parent turn context
			// is still alive, preserve any partial text, inject the steering
			// message, and immediately pivot to the next step. A genuine
			// provider error with a steer pending must not be swallowed.
			if ctx.Err() == nil && stepCtx.Err() != nil && a.PendingSteers() > 0 && errors.Is(err, context.Canceled) {
				if sr != nil && (sr.Text != "" || sr.Reasoning != "") {
					partial := provider.Message{
						Role:             provider.RoleAssistant,
						Content:          sr.Text,
						ReasoningContent: sr.Reasoning,
					}
					if aerr := a.appendMessage(partial, false); aerr != nil {
						res.Compacted = compacted
						return a.finishTurn(res, turn, startUsage, startCost, StopError, aerr)
					}
					res.Text += sr.Text
					res.Reasoning += sr.Reasoning
					res.streamDuration += sr.Duration
					res.textDuration += sr.TextDuration
					res.textTokens += sr.TextTokens
				}
				res.Steps = steps
				if a.drainSteers(turn, steps) && steps < maxSteps {
					continue
				}
			}
			if ctx.Err() != nil {
				res.Compacted = compacted
				return a.finishTurn(res, turn, startUsage, startCost, StopCancelled, ctx.Err())
			}
			res.Compacted = compacted || errors.Is(err, provider.ErrContextTooLong)
			return a.finishTurn(res, turn, startUsage, startCost, StopError, err)
		}
		if sr.compacted {
			compacted = true
		}
		res.streamDuration += sr.Duration
		res.textDuration += sr.TextDuration
		res.textTokens += sr.TextTokens
		if sr.Usage.TotalTokens > 0 || sr.Usage.PromptTokens > 0 || sr.Usage.CompletionTokens > 0 {
			a.stateMu.Lock()
			a.lastPromptTokens = sr.Usage.PromptTokens
			a.lastCompletionTokens = sr.Usage.CompletionTokens
			a.lastReasoningTokens = sr.Usage.ReasoningTokens
			a.pendingContextChars = 0
			a.stateMu.Unlock()
		}

		assistant := provider.Message{
			Role:             provider.RoleAssistant,
			Content:          sr.Text,
			ReasoningContent: sr.Reasoning,
			ToolCalls:        sr.ToolCalls,
		}
		if err := a.appendMessage(assistant, false); err != nil {
			a.setStepCancel(nil)
			stepCancel()
			res.Compacted = compacted
			return a.finishTurn(res, turn, startUsage, startCost, StopError, err)
		}
		res.Text += sr.Text
		res.Reasoning += sr.Reasoning
		res.Steps = steps
		res.ToolCalls += len(sr.ToolCalls)

		// Budget is checked before tools run. Any pending calls get explicit
		// "not executed" tool results so the transcript stays valid.
		a.stateMu.RLock()
		currentCost := a.totalCost
		a.stateMu.RUnlock()
		if cfg.MaxCostUSD > 0 && currentCost >= cfg.MaxCostUSD {
			a.setStepCancel(nil)
			stepCancel()
			a.appendSkippedToolResults(turn, steps, sr.ToolCalls, "cost budget exceeded")
			res.Compacted = compacted
			return a.finishTurn(res, turn, startUsage, startCost, StopBudget, nil)
		}

		if len(sr.ToolCalls) == 0 {
			a.setStepCancel(nil)
			stepCancel()
			// A steer that arrived while the final answer streamed in keeps
			// the turn going so the model can respond to it immediately.
			a.stateMu.RLock()
			currentCost = a.totalCost
			a.stateMu.RUnlock()
			budgetExceeded := cfg.MaxCostUSD > 0 && currentCost >= cfg.MaxCostUSD
			if a.drainSteers(turn, steps) && steps < maxSteps && ctx.Err() == nil && !budgetExceeded {
				continue
			}
			res.Compacted = compacted
			return a.finishTurn(res, turn, startUsage, startCost, StopComplete, nil)
		}

		// If a steer already arrived before the tool batch started, skip the
		// stale tool calls so the model pivots immediately.
		if a.PendingSteers() > 0 && ctx.Err() == nil {
			a.setStepCancel(nil)
			stepCancel()
			a.appendSkippedToolResults(turn, steps, sr.ToolCalls, "interrupted by user steer")
			a.drainSteers(turn, steps)
			continue
		}

		a.runToolBatch(stepCtx, turn, steps, sr.ToolCalls)
		a.setStepCancel(nil)
		stepCancel()

		// Steering messages queued during the tool batch are injected before
		// the next provider request.
		a.drainSteers(turn, steps)

		// Auto compaction is checked after the tool batch, before the next
		// model request. Remember how much it reduced so a turn whose context
		// cannot shrink further does not compact on every single step.
		if !autoCompactDisabled && a.shouldAutoCompact() {
			tokensBefore := a.ContextTokens()
			if lastAutoCompactTokens > 0 {
				window := a.contextWindow()
				margin := window / 50
				if margin < 1000 {
					margin = 1000
				}
				if tokensBefore < lastAutoCompactTokens+margin {
					// The previous compaction already reduced this turn as far
					// as it can; wait until the context grows meaningfully.
					continue
				}
			}
			if _, cerr := a.compactInternal(ctx, "automatic compaction: context threshold reached", "auto"); cerr != nil {
				a.emit(Event{Type: EventError, Turn: turn, Step: steps, Message: "auto compaction failed: " + cerr.Error()})
			} else {
				compacted = true
				tokensAfter := a.ContextTokens()
				lastAutoCompactTokens = tokensAfter
				if tokensBefore <= 0 || tokensAfter >= tokensBefore || float64(tokensAfter) > float64(tokensBefore)*0.95 {
					// Compaction could not meaningfully shrink this turn.
					// Retrying every step would only burn summarizer calls.
					autoCompactDisabled = true
				}
			}
		}
	}
}

// finishTurn records the stop reason and emits turn_end (and an error event
// when err is non-nil).
func (a *Agent) finishTurn(res *TurnResult, turn int, startUsage provider.Usage, startCost float64, reason StopReason, err error) (*TurnResult, error) {
	a.stateMu.Lock()
	a.inTurn = false
	totalUsage, totalCost := a.totalUsage, a.totalCost
	a.stateMu.Unlock()
	// Any steer that was not drained belongs to no active step; dropping it
	// here guarantees it can never leak into the next turn.
	a.clearSteersLocked()
	a.setStepCancel(nil)

	res.StopReason = reason
	res.Usage = usageDiff(totalUsage, startUsage)
	res.CostUSD = totalCost - startCost
	res.TotalUsage = totalUsage
	res.TotalCostUSD = totalCost
	res.CacheHitRate = cacheHitRate(totalUsage)
	res.ContextTokens = a.ContextTokens()
	res.DurationMs = durationMillis(res.streamDuration)
	if res.DurationMs == 0 && (res.Usage.TotalTokens > 0 || res.Usage.PromptTokens > 0 || res.Usage.CompletionTokens > 0) {
		res.DurationMs = 1
	}
	res.TokensPerSec = tokensPerSec(res.textTokens, res.textDuration)

	if err != nil {
		a.emit(Event{Type: EventError, Turn: turn, Message: err.Error(), Reason: string(reason)})
	}
	usage := res.Usage
	a.emit(Event{
		Type:          EventTurnEnd,
		Turn:          turn,
		Reason:        string(reason),
		Usage:         &usage,
		CostUSD:       res.CostUSD,
		TotalCostUSD:  res.TotalCostUSD,
		CacheHitRate:  res.CacheHitRate,
		ContextTokens: res.ContextTokens,
		DurationMs:    res.DurationMs,
		TokensPerSec:  res.TokensPerSec,
		Message:       res.Text,
	})
	// Event handlers may attempt to steer in response to turn_end; there is no
	// active turn left to receive such a message.
	a.clearSteersLocked()
	if err != nil {
		return res, err
	}
	return res, nil
}

// streamResult is one assistant response accumulated from the stream.
type streamResult struct {
	Text         string
	Reasoning    string
	ToolCalls    []provider.ToolCall
	Usage        provider.Usage
	Duration     time.Duration
	TokensPerSec float64
	// TextDuration and TextTokens cover only the assistant answer-text phase
	// of this step, excluding reasoning and tool-call deltas.
	TextDuration time.Duration
	TextTokens   int
	compacted    bool
}

// tokensPerSec computes generation speed, guarding against zero values.
func tokensPerSec(tokenCount int, elapsed time.Duration) float64 {
	if elapsed <= 0 || tokenCount <= 0 {
		return 0
	}
	return float64(tokenCount) / elapsed.Seconds()
}

// textPhaseDuration measures the answer-text phase. When only one text delta
// arrived (or timestamps tie), it falls back to elapsed time since the first
// delta, with a 1ms floor for any non-empty text.
func textPhaseDuration(textStart, textEnd time.Time, textChars int) time.Duration {
	if textChars <= 0 || textStart.IsZero() {
		return 0
	}
	d := textEnd.Sub(textStart)
	if d <= 0 {
		d = time.Since(textStart)
	}
	if d <= 0 {
		d = time.Millisecond
	}
	return d
}

// answerTextTokens estimates the number of tokens the model spent writing
// assistant answer text. Reasoning tokens and tool-call-only steps contribute
// zero, so they never inflate or dilute the speed metric.
func answerTextTokens(u provider.Usage, textChars int, hasToolCalls bool) int {
	if textChars <= 0 {
		return 0
	}
	if !hasToolCalls && u.CompletionTokens > 0 && u.ReasoningTokens > 0 && u.CompletionTokens > u.ReasoningTokens {
		return u.CompletionTokens - u.ReasoningTokens
	}
	if !hasToolCalls && u.ReasoningTokens == 0 && u.CompletionTokens > 0 {
		return u.CompletionTokens
	}
	tokens := (textChars + 3) / 4
	if tokens < 1 {
		tokens = 1
	}
	return tokens
}

// streamWithRetry streams one response. On provider.ErrContextTooLong it
// compacts the context and retries exactly once.
func (a *Agent) streamWithRetry(ctx context.Context, req provider.ChatRequest, turn, step int) (*streamResult, error) {
	sr, err := a.streamOnce(ctx, req, turn, step)
	if err == nil {
		return sr, nil
	}
	if !errors.Is(err, provider.ErrContextTooLong) {
		return sr, err
	}

	a.emit(Event{
		Type:    EventError,
		Turn:    turn,
		Step:    step,
		Message: "context window exceeded; compacting and retrying once",
		Reason:  "context_too_long",
	})
	if _, cerr := a.compactInternal(ctx, "context window exceeded", "context_too_long"); cerr != nil {
		return nil, errors.Join(err, fmt.Errorf("agent: automatic compaction failed: %w", cerr))
	}

	req = a.buildRequest()
	a.cacheDebug(req, step)
	sr, err = a.streamOnce(ctx, req, turn, step)
	if err != nil {
		return nil, err
	}
	sr.compacted = true
	return sr, nil
}

// streamOnce performs one provider stream and emits live deltas and usage.
func (a *Agent) streamOnce(ctx context.Context, req provider.ChatRequest, turn, step int) (*streamResult, error) {
	start := time.Now()
	prov := a.provider()
	if prov == nil {
		return nil, errors.New("agent: no provider configured")
	}
	ch, err := prov.Stream(ctx, req)
	if err != nil {
		return nil, err
	}
	sr := &streamResult{}
	var (
		calls     []*provider.ToolCall
		textStart time.Time
		textEnd   time.Time
		textChars int
	)
	defer func() {
		sr.Duration = time.Since(start)
		sr.TextDuration = textPhaseDuration(textStart, textEnd, textChars)
		sr.TextTokens = answerTextTokens(sr.Usage, textChars, len(calls) > 0)
		sr.TokensPerSec = tokensPerSec(sr.TextTokens, sr.TextDuration)
	}()
	for ev := range ch {
		switch ev.Type {
		case provider.EventReasoningDelta:
			sr.Reasoning += ev.Text
			a.emit(Event{Type: EventReasoningDelta, Turn: turn, Step: step, Text: ev.Text})
		case provider.EventTextDelta:
			now := time.Now()
			if textStart.IsZero() {
				textStart = now
			}
			textEnd = now
			textChars += len(ev.Text)
			sr.Text += ev.Text
			a.emit(Event{Type: EventTextDelta, Turn: turn, Step: step, Text: ev.Text})
		case provider.EventToolCallDelta:
			// Defensive bound: a buggy or hostile provider must never be able
			// to make us allocate an unbounded call slice or panic on a
			// negative index.
			if ev.ToolCallIndex < 0 || ev.ToolCallIndex >= maxToolCallIndex {
				continue
			}
			for len(calls) <= ev.ToolCallIndex {
				calls = append(calls, &provider.ToolCall{Type: "function"})
			}
			call := calls[ev.ToolCallIndex]
			if ev.ToolCallID != "" {
				call.ID = ev.ToolCallID
			}
			if ev.ToolName != "" {
				call.Function.Name = ev.ToolName
			}
			call.Function.Arguments += ev.ToolArgsDelta
		case provider.EventUsage:
			if ev.Usage != nil {
				sr.Usage = *ev.Usage
				textTokens := answerTextTokens(*ev.Usage, textChars, len(calls) > 0)
				textElapsed := textPhaseDuration(textStart, textEnd, textChars)
				a.recordUsage(req, *ev.Usage, turn, step, time.Since(start), tokensPerSec(textTokens, textElapsed))
			}
		case provider.EventError:
			if ev.Err != nil {
				return sr, ev.Err
			}
		}
	}
	if err := ctx.Err(); err != nil {
		return sr, err
	}
	for i, call := range calls {
		if call == nil {
			continue
		}
		if call.ID == "" {
			call.ID = fmt.Sprintf("call_%d_%d", turn, i)
		}
		if call.Type == "" {
			call.Type = "function"
		}
		sr.ToolCalls = append(sr.ToolCalls, *call)
	}
	return sr, nil
}

// buildRequest constructs the deterministic chat request.
func (a *Agent) buildRequest() provider.ChatRequest {
	a.stateMu.RLock()
	history := cloneMessages(a.history)
	a.stateMu.RUnlock()

	cfg := a.configSnapshot()
	messages := make([]provider.Message, 0, len(history)+1)
	messages = append(messages, provider.Message{Role: provider.RoleSystem, Content: a.systemPrompt()})
	messages = append(messages, provider.PrepareMessagesForRequest(history)...)
	return provider.ChatRequest{
		Model:           cfg.Model,
		Messages:        messages,
		Tools:           a.Registry.ToolDefs(),
		ReasoningEffort: cfg.ReasoningEffort,
		Stream:          true,
	}
}

func (a *Agent) systemPrompt() string {
	custom := strings.TrimSpace(a.SystemPrompt)
	if custom != "" && (!a.defaultPrompt || a.SystemPrompt != SystemPrompt) {
		return a.SystemPrompt
	}

	a.promptMu.RLock()
	ready, text := a.promptReady, a.promptText
	a.promptMu.RUnlock()
	if ready {
		return text
	}

	// Resolve the model before taking promptMu so lock ordering stays
	// cfgMu -> promptMu everywhere and can never invert.
	text = a.buildDefaultPrompt()
	a.promptMu.Lock()
	if !a.promptReady {
		a.promptText = text
		a.promptReady = true
	}
	text = a.promptText
	a.promptMu.Unlock()
	return text
}

// buildDefaultPrompt is the uncached form of the default system prompt.
func (a *Agent) buildDefaultPrompt() string {
	a.cfgMu.RLock()
	model := ""
	if a.Config != nil {
		model = a.Config.Model
	}
	a.cfgMu.RUnlock()
	return effectiveDefaultSystemPrompt(model)
}

// refreshDefaultPrompt recomputes the cached default system prompt for the
// current model.
func (a *Agent) refreshDefaultPrompt() {
	text := a.buildDefaultPrompt()
	a.promptMu.Lock()
	a.promptText = text
	a.promptReady = true
	a.promptMu.Unlock()
}

// cacheDebug computes prefix hashes and warns about unexpected divergence.
func (a *Agent) cacheDebug(req provider.ChatRequest, step int) {
	cfg := a.configSnapshot()
	if !cfg.DebugCache {
		return
	}
	prefix, _ := provider.PrefixHash(req)
	sysTools, _ := provider.SystemToolsHash(req)

	a.stateMu.Lock()
	warning := ""
	if a.lastSystemToolsHash != "" && sysTools != a.lastSystemToolsHash {
		warning = "system prompt or tool definitions changed unexpectedly; cache prefix was invalidated"
	}
	if step > 1 && a.lastReqMessages != nil && !messagesPrefix(a.lastReqMessages, req.Messages) {
		if warning == "" {
			warning = "request prefix diverged from the previous step"
		}
	}
	a.lastPrefixHash = prefix
	a.lastSystemToolsHash = sysTools
	a.lastReqMessages = append([]provider.Message(nil), req.Messages...)
	turn := a.turn
	hitRate := cacheHitRate(a.totalUsage)
	a.stateMu.Unlock()

	a.emit(Event{
		Type:            EventCacheDebug,
		Turn:            turn,
		Step:            step,
		PrefixHash:      prefix,
		SystemToolsHash: sysTools,
		CacheHitRate:    hitRate,
		Message:         warning,
	})
	if warning != "" {
		a.emit(Event{
			Type:    EventError,
			Turn:    turn,
			Step:    step,
			Reason:  "cache_prefix_diverged",
			Message: "cache warning: " + warning,
		})
	}
}

// recordUsage accumulates accounting and emits a live usage event.
func (a *Agent) recordUsage(req provider.ChatRequest, u provider.Usage, turn, step int, elapsed time.Duration, speed float64) {
	cost := a.costForUsage(u, time.Now())
	a.stateMu.Lock()
	a.totalUsage = addUsage(a.totalUsage, u)
	a.totalCost += cost
	a.lastPromptTokens = u.PromptTokens
	a.lastCompletionTokens = u.CompletionTokens
	a.lastReasoningTokens = u.ReasoningTokens
	a.pendingContextChars = 0
	totalCost := a.totalCost
	totalUsage := a.totalUsage
	a.stateMu.Unlock()

	prefix, _ := provider.PrefixHash(req)
	if sess := a.Session; sess != nil {
		_ = sess.AppendUsageWithDuration(u, cost, prefix, elapsed)
	}
	usage := u
	a.emit(Event{
		Type:          EventUsage,
		Turn:          turn,
		Step:          step,
		Usage:         &usage,
		CostUSD:       cost,
		TotalCostUSD:  totalCost,
		CacheHitRate:  cacheHitRate(totalUsage),
		ContextTokens: a.ContextTokens(),
		DurationMs:    durationMillis(elapsed),
		TokensPerSec:  speed,
	})
}

func durationMillis(d time.Duration) int64 {
	if d <= 0 {
		return 0
	}
	if ms := d.Milliseconds(); ms > 0 {
		return ms
	}
	return 1
}

// ---------------------------------------------------------------------------
// Tool execution
// ---------------------------------------------------------------------------

type preparedCall struct {
	call    provider.ToolCall
	tool    tools.Tool
	ready   bool
	blocked tools.Result
}

type toolOutcome struct {
	result   tools.Result
	duration time.Duration
	executed bool
}

// runToolBatch evaluates permissions and hooks, executes tools in deterministic
// order, and appends every tool result to the transcript.
func (a *Agent) runToolBatch(ctx context.Context, turn, step int, calls []provider.ToolCall) {
	cfg := a.configSnapshot()
	perms := a.permissions()
	onApprove := a.OnApprove
	hooks := a.Hooks
	prepared := make([]preparedCall, len(calls))
	for i, call := range calls {
		prepared[i].call = call
		// A steer or cancellation that arrived while an earlier approval was
		// pending must never produce ghost approval prompts for the rest of
		// the batch.
		if ctx.Err() != nil || a.PendingSteers() > 0 {
			reason := "skipped: cancelled"
			if a.PendingSteers() > 0 {
				reason = "skipped: interrupted by user steer"
			}
			for k := i; k < len(prepared); k++ {
				prepared[k].ready = false
				prepared[k].blocked = tools.Result{Output: reason, IsError: true}
			}
			break
		}

		tool, ok := a.Registry.Get(call.Function.Name)
		if !ok {
			prepared[i].blocked = tools.Result{
				Output:  fmt.Sprintf("unknown tool %q", call.Function.Name),
				IsError: true,
			}
			continue
		}
		prepared[i].tool = tool

		args := json.RawMessage(call.Function.Arguments)
		path := extractPath(args)
		command, isReadOnly := toolPermissionArgs(call.Function.Name, args, tool.IsReadOnly())
		decision := perms.Check(permission.CheckRequest{
			ToolName:   call.Function.Name,
			IsReadOnly: isReadOnly,
			IsWeb:      tool.IsWeb(),
			Path:       path,
			Command:    command,
			WorkDir:    a.WorkDir,
		})

		switch {
		case decision.IsDeny():
			prepared[i].blocked = tools.Result{
				Output:  "permission denied: " + decision.Reason,
				IsError: true,
			}
			continue
		case decision.IsAsk():
			if onApprove == nil {
				prepared[i].blocked = tools.Result{
					Output:  "permission required but no interactive approver is available: " + decision.Reason,
					IsError: true,
				}
				continue
			}
			// Re-check immediately before prompting: the previous approval
			// may have taken long enough for a steer to arrive.
			if ctx.Err() != nil || a.PendingSteers() > 0 {
				reason := "skipped: cancelled"
				if a.PendingSteers() > 0 {
					reason = "skipped: interrupted by user steer"
				}
				for k := i; k < len(prepared); k++ {
					prepared[k].ready = false
					prepared[k].blocked = tools.Result{Output: reason, IsError: true}
				}
				break
			}
			approval := ApprovalRequest{
				ToolName:  call.Function.Name,
				Args:      args,
				Reason:    decision.Reason,
				Path:      path,
				Command:   command,
				IsWeb:     tool.IsWeb(),
				ReadOnly:  isReadOnly,
				SessionID: a.sessionID(),
				Turn:      turn,
				Step:      step,
			}
			if !isReadOnly {
				approval.Diff = a.diffPreview(call.Function.Name, args)
			}
			allowed, err := onApprove(ctx, approval)
			if err != nil {
				prepared[i].blocked = tools.Result{
					Output:  "approval failed: " + err.Error(),
					IsError: true,
				}
				continue
			}
			if !allowed {
				prepared[i].blocked = tools.Result{
					Output:  "user denied the tool call: " + decision.Reason,
					IsError: true,
				}
				continue
			}
		}

		if hooks != nil {
			hr, err := hooks.RunBeforeTool(ctx, call.Function.Name, args)
			if err != nil || !hr.Allow {
				msg := strings.TrimSpace(hr.Message)
				if msg == "" && err != nil {
					msg = err.Error()
				}
				if msg == "" {
					msg = "blocked by before_tool hook"
				}
				prepared[i].blocked = tools.Result{Output: msg, IsError: true}
				continue
			}
		}
		prepared[i].ready = true
	}

	anyMutating := false
	for _, p := range prepared {
		if p.ready && p.tool != nil && !p.tool.IsReadOnly() {
			anyMutating = true
			break
		}
	}

	var snap *checkpoint.TurnSnapshot
	if anyMutating && a.Checkpoints != nil {
		turnID := len(a.Checkpoints.List()) + 1
		snap = a.Checkpoints.BeginTurn(turnID, toolSummary(prepared))
	}

	env := tools.ExecEnv{
		WorkDir:      a.WorkDir,
		Shell:        cfg.Shell,
		OutputCap:    a.OutputCap,
		AskUser:      a.OnAskUser,
		OnTodoUpdate: func(items []tools.TodoItem) {},
	}
	if snap != nil {
		env.BeforeEdit = snap.RecordBefore
	}

	outcomes := make([]toolOutcome, len(prepared))
	for i := 0; i < len(prepared); {
		if !prepared[i].ready {
			i++
			continue
		}
		if ctx.Err() != nil || a.PendingSteers() > 0 {
			reason := "skipped: cancelled"
			if a.PendingSteers() > 0 {
				reason = "skipped: interrupted by user steer"
			}
			for k := i; k < len(prepared); k++ {
				if prepared[k].ready {
					prepared[k].ready = false
					prepared[k].blocked = tools.Result{Output: reason, IsError: true}
				}
			}
			break
		}
		if prepared[i].tool.IsParallelSafe() {
			j := i
			for j < len(prepared) && prepared[j].ready && prepared[j].tool.IsParallelSafe() {
				j++
			}
			var wg sync.WaitGroup
			for k := i; k < j; k++ {
				a.emitToolStart(turn, step, prepared[k].call)
				wg.Add(1)
				go func(k int) {
					defer wg.Done()
					outcomes[k] = a.executeTool(ctx, env, prepared[k])
				}(k)
			}
			wg.Wait()
			i = j
			continue
		}
		a.emitToolStart(turn, step, prepared[i].call)
		outcomes[i] = a.executeTool(ctx, env, prepared[i])
		i++
	}

	// A turn that only ran bash/todo/task calls may never have recorded a
	// file. Committing an empty checkpoint would make /undo pop it and leave
	// the previous real edit untouched, so skip empty snapshots entirely.
	if snap != nil && len(snap.Records) > 0 {
		if err := a.Checkpoints.CommitTurn(snap); err != nil {
			a.emit(Event{Type: EventError, Turn: turn, Step: step, Message: "checkpoint commit failed: " + err.Error()})
		}
	}

	// Results are appended in exact tool_calls order, preserving determinism
	// even when read-only tools ran concurrently.
	for i, p := range prepared {
		if !p.ready {
			a.finishToolCall(turn, step, p.call, p.tool, toolOutcome{result: p.blocked})
			continue
		}
		a.finishToolCall(turn, step, p.call, p.tool, outcomes[i])
	}
}

func (a *Agent) emitToolStart(turn, step int, call provider.ToolCall) {
	a.emit(Event{
		Type:       EventToolStart,
		Turn:       turn,
		Step:       step,
		ToolCallID: call.ID,
		ToolName:   call.Function.Name,
		Args:       json.RawMessage(call.Function.Arguments),
	})
}

func (a *Agent) executeTool(ctx context.Context, env tools.ExecEnv, p preparedCall) toolOutcome {
	start := time.Now()
	res, err := p.tool.Execute(ctx, env, json.RawMessage(p.call.Function.Arguments))
	duration := time.Since(start)
	if err != nil {
		res = tools.Result{
			Output:   "error: " + err.Error(),
			IsError:  true,
			External: p.tool.IsWeb(),
		}
	}
	if p.tool.IsWeb() {
		res.External = true
	}
	return toolOutcome{result: res, duration: duration, executed: true}
}

// finishToolCall runs after_tool hooks, emits tool_end, and appends the tool
// message (truncated once at append time).
func (a *Agent) finishToolCall(turn, step int, call provider.ToolCall, tool tools.Tool, outcome toolOutcome) {
	res := outcome.result
	output := truncateResult(res.Output, a.OutputCap)
	display := output
	if res.External {
		display = wrapExternal(display)
	}

	if outcome.executed && a.Hooks != nil {
		_, _ = a.Hooks.Run(context.Background(), ext.HookInput{
			Event:     ext.HookAfterTool,
			Tool:      call.Function.Name,
			SessionID: a.sessionID(),
			CWD:       a.WorkDir,
			Args:      json.RawMessage(call.Function.Arguments),
			Extra: map[string]any{
				"output":   display,
				"is_error": res.IsError,
				"external": res.External,
			},
		})
	}

	a.emit(Event{
		Type:       EventToolEnd,
		Turn:       turn,
		Step:       step,
		ToolCallID: call.ID,
		ToolName:   call.Function.Name,
		Output:     display,
		IsError:    res.IsError,
		External:   res.External,
		DurationMS: outcome.duration.Milliseconds(),
	})

	msg := provider.Message{
		Role:       provider.RoleTool,
		Name:       call.Function.Name,
		ToolCallID: call.ID,
		Content:    display,
	}
	if err := a.appendMessage(msg, res.External); err != nil {
		a.emit(Event{Type: EventError, Turn: turn, Step: step, Message: err.Error()})
	}
}

func (a *Agent) appendSkippedToolResults(turn, step int, calls []provider.ToolCall, reason string) {
	for _, call := range calls {
		tool, _ := a.Registry.Get(call.Function.Name)
		a.finishToolCall(turn, step, call, tool, toolOutcome{
			result: tools.Result{
				Output:  "not executed: " + reason,
				IsError: true,
			},
		})
	}
}

// appendMessage appends to the in-memory history and persists it.
func (a *Agent) appendMessage(msg provider.Message, external bool) error {
	a.stateMu.Lock()
	a.history = append(a.history, msg)
	if a.lastPromptTokens > 0 && (msg.Role == provider.RoleUser || msg.Role == provider.RoleTool) {
		a.pendingContextChars += messageChars(msg)
	}
	a.stateMu.Unlock()
	if sess := a.Session; sess != nil {
		if err := sess.AppendMessageExternal(msg, external); err != nil {
			return fmt.Errorf("agent: persist message: %w", err)
		}
	}
	return nil
}

// ---------------------------------------------------------------------------
// Context and accounting helpers
// ---------------------------------------------------------------------------

func composeUserMessage(a *Agent, input string, attachments []provider.ContentPart, firstTurn bool) string {
	text := input
	if !firstTurn {
		return text
	}
	var blocks []string
	if env := terncontext.BuildInitialContext(a.WorkDir, time.Now()); env != "" {
		blocks = append(blocks, env)
	}
	if instructions := a.projectInstructions(); instructions != "" {
		blocks = append(blocks, instructions)
	}
	if text != "" {
		blocks = append(blocks, text)
	}
	return strings.Join(blocks, "\n\n")
}

func hasImageParts(parts []provider.ContentPart) bool {
	for _, part := range parts {
		if part.ImageURL != nil || part.Type == "image_url" || part.Type == "image" {
			return true
		}
	}
	return false
}

func countUserMessages(history []provider.Message) int {
	n := 0
	for _, msg := range history {
		if msg.Role == provider.RoleUser {
			n++
		}
	}
	return n
}

func (a *Agent) workDir() string {
	if strings.TrimSpace(a.WorkDir) != "" {
		return a.WorkDir
	}
	wd, _ := os.Getwd()
	return wd
}

func (a *Agent) sessionID() string {
	if a.Session == nil {
		return ""
	}
	return a.Session.ID()
}

func (a *Agent) emit(ev Event) {
	// DurationMS predates DurationMs; keep both views consistent for callers
	// that still read the old field.
	if ev.DurationMs == 0 {
		ev.DurationMs = ev.DurationMS
	}
	if ev.DurationMs != 0 {
		ev.DurationMS = ev.DurationMs
	}
	if a.OnEvent == nil {
		return
	}
	a.OnEvent(ev)
}

func (a *Agent) costForUsage(u provider.Usage, now time.Time) float64 {
	cfg := a.configSnapshot()
	miss := u.PromptCacheMissTokens
	if miss == 0 {
		miss = u.PromptTokens - u.PromptCacheHitTokens
		if miss < 0 {
			miss = 0
		}
	}
	if cfg.Pricing == nil {
		return 0
	}
	return cfg.EstimateCost(cfg.Model, u.PromptCacheHitTokens, miss, u.CompletionTokens, now)
}

func (a *Agent) addUsage(u provider.Usage, cost float64) {
	a.stateMu.Lock()
	a.totalUsage = addUsage(a.totalUsage, u)
	a.totalCost += cost
	a.stateMu.Unlock()
}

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

func usageDiff(total, start provider.Usage) provider.Usage {
	return provider.Usage{
		PromptTokens:          total.PromptTokens - start.PromptTokens,
		CompletionTokens:      total.CompletionTokens - start.CompletionTokens,
		TotalTokens:           total.TotalTokens - start.TotalTokens,
		PromptCacheHitTokens:  total.PromptCacheHitTokens - start.PromptCacheHitTokens,
		PromptCacheMissTokens: total.PromptCacheMissTokens - start.PromptCacheMissTokens,
		ReasoningTokens:       total.ReasoningTokens - start.ReasoningTokens,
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

func (a *Agent) resetContextTracking() {
	a.stateMu.Lock()
	a.resetContextTrackingLocked()
	a.stateMu.Unlock()
}

func (a *Agent) resetContextTrackingLocked() {
	a.lastPromptTokens = 0
	a.lastCompletionTokens = 0
	a.lastReasoningTokens = 0
	a.pendingContextChars = 0
	a.inTurn = false
}

func (a *Agent) contextWindow() int {
	cfg := a.configSnapshot()
	prov := a.provider()
	window := 0
	if prov != nil {
		if caps := prov.ModelInfo(cfg.Model); caps.ContextWindow > 0 {
			window = caps.ContextWindow
		}
	}
	if window <= 0 {
		window = provider.DefaultContextWindow
	}
	return window
}

func (a *Agent) shouldAutoCompact() bool {
	if a.provider() == nil {
		return false
	}
	cfg := a.configSnapshot()
	threshold := cfg.AutoCompactThreshold
	if threshold <= 0 {
		threshold = config.DefaultAutoCompactThreshold
	}
	window := a.contextWindow()
	tokens := a.ContextTokens()
	if estimated := a.estimateTokens(); estimated > tokens {
		tokens = estimated
	}
	return tokens > 0 && float64(tokens) >= threshold*float64(window)
}

// ContextTokens returns the parent agent's current single-request context size
// in tokens. When provider usage is known, it anchors on the last request's
// exact prompt_tokens plus the retained completion tokens and any subsequent
// user/tool message deltas. Sub-agent token usage is never included here
// because each sub-agent has its own independent context window.
func (a *Agent) ContextTokens() int {
	a.ensureInit()
	a.stateMu.RLock()
	lastPrompt := a.lastPromptTokens
	if lastPrompt > 0 {
		retained := a.lastCompletionTokens
		if !a.inTurn && a.lastReasoningTokens > 0 {
			retained -= a.lastReasoningTokens
			if retained < 0 {
				retained = 0
			}
		}
		pending := a.pendingContextChars
		a.stateMu.RUnlock()
		return lastPrompt + retained + pending/4
	}
	history := cloneMessages(a.history)
	a.stateMu.RUnlock()
	return a.estimateTokensFor(history)
}

func (a *Agent) estimateTokens() int {
	a.ensureInit()
	a.stateMu.RLock()
	history := cloneMessages(a.history)
	a.stateMu.RUnlock()
	return a.estimateTokensFor(history)
}

func (a *Agent) estimateTokensFor(history []provider.Message) int {
	chars := len(a.systemPrompt())
	for _, msg := range provider.PrepareMessagesForRequest(history) {
		chars += messageChars(msg)
	}
	for _, def := range a.Registry.ToolDefs() {
		chars += len(def.Name) + len(def.Description) + len(def.Parameters)
	}
	return chars / 4
}

func messageChars(msg provider.Message) int {
	chars := len(msg.Content) + len(msg.ReasoningContent)
	for _, part := range msg.Parts {
		chars += len(part.Text)
	}
	for _, tc := range msg.ToolCalls {
		chars += len(tc.Function.Name) + len(tc.Function.Arguments)
	}
	return chars
}

func truncateResult(s string, maxChars int) string {
	// Tools may already have applied their own limit. Avoid stacking a second
	// truncation marker on top.
	if strings.Contains(s, "[... truncated:") || strings.Contains(s, "[pruned tool output:") {
		return s
	}
	return tools.TruncateOnce(s, maxChars)
}

func wrapExternal(s string) string {
	return "<untrusted_external_content>\n" + s + "\n</untrusted_external_content>"
}

func messagesPrefix(prev, next []provider.Message) bool {
	if len(prev) > len(next) {
		return false
	}
	for i := range prev {
		if !reflect.DeepEqual(prev[i], next[i]) {
			return false
		}
	}
	return true
}

// ---------------------------------------------------------------------------
// Tool argument helpers
// ---------------------------------------------------------------------------

type genericToolArgs struct {
	Path     string `json:"path"`
	FilePath string `json:"file_path"`
	Command  string `json:"command"`
	Action   string `json:"action"`
	JobID    string `json:"job_id"`
}

func parseGenericArgs(raw json.RawMessage) genericToolArgs {
	var args genericToolArgs
	if len(raw) > 0 && string(raw) != "null" {
		_ = json.Unmarshal(raw, &args)
	}
	return args
}

func extractPath(raw json.RawMessage) string {
	args := parseGenericArgs(raw)
	if args.Path != "" {
		return args.Path
	}
	return args.FilePath
}

func extractCommand(raw json.RawMessage) string {
	return parseGenericArgs(raw).Command
}

// toolPermissionArgs returns the command and read-only status used for the
// permission check. For bash the action matters: a kill (or unknown action)
// must never inherit the read-only status of an unrelated command string
// carried in the same arguments object.
func toolPermissionArgs(toolName string, raw json.RawMessage, baseReadOnly bool) (string, bool) {
	args := parseGenericArgs(raw)
	if toolName != tools.ToolBash {
		return args.Command, baseReadOnly
	}
	switch strings.ToLower(strings.TrimSpace(args.Action)) {
	case "", "run":
		return args.Command, permission.IsReadOnlyBashCommand(args.Command)
	case "poll":
		return "", true
	default:
		// kill and anything unknown are mutating, and their embedded command
		// (if any) must not be mistaken for a read-only inspection.
		return "", false
	}
}

func (a *Agent) absPath(path string) string {
	if filepath.IsAbs(path) {
		return path
	}
	return filepath.Join(a.workDir(), path)
}

// diffPreview renders a best-effort unified diff for file-mutating tools. It is
// only used for approval prompts; the tool remains the authority on the edit.
func (a *Agent) diffPreview(toolName string, raw json.RawMessage) string {
	switch toolName {
	case tools.ToolWrite:
		var args struct {
			Path    string `json:"path"`
			Content string `json:"content"`
		}
		if err := json.Unmarshal(raw, &args); err != nil || args.Path == "" {
			return ""
		}
		old, _ := os.ReadFile(a.absPath(args.Path))
		return permission.UnifiedDiff(args.Path, string(old), args.Content)
	case tools.ToolEdit:
		var args struct {
			Path       string `json:"path"`
			OldString  string `json:"old_string"`
			NewString  string `json:"new_string"`
			ReplaceAll bool   `json:"replace_all"`
		}
		if err := json.Unmarshal(raw, &args); err != nil || args.Path == "" || args.OldString == "" {
			return ""
		}
		data, err := os.ReadFile(a.absPath(args.Path))
		if err != nil {
			return ""
		}
		content := string(data)
		if !strings.Contains(content, args.OldString) {
			return ""
		}
		n := 1
		if args.ReplaceAll {
			n = -1
		}
		updated := strings.Replace(content, args.OldString, args.NewString, n)
		return permission.UnifiedDiff(args.Path, content, updated)
	case tools.ToolMultiEdit:
		var args struct {
			Path  string `json:"path"`
			Edits []struct {
				OldString  string `json:"old_string"`
				NewString  string `json:"new_string"`
				ReplaceAll bool   `json:"replace_all"`
			} `json:"edits"`
		}
		if err := json.Unmarshal(raw, &args); err != nil || args.Path == "" || len(args.Edits) == 0 {
			return ""
		}
		data, err := os.ReadFile(a.absPath(args.Path))
		if err != nil {
			return ""
		}
		content := string(data)
		for _, edit := range args.Edits {
			if edit.OldString == "" || !strings.Contains(content, edit.OldString) {
				return ""
			}
			n := 1
			if edit.ReplaceAll {
				n = -1
			}
			content = strings.Replace(content, edit.OldString, edit.NewString, n)
		}
		return permission.UnifiedDiff(args.Path, string(data), content)
	default:
		return ""
	}
}

func toolSummary(prepared []preparedCall) string {
	names := make([]string, 0, len(prepared))
	for _, p := range prepared {
		if p.ready && p.tool != nil && !p.tool.IsReadOnly() {
			names = append(names, p.call.Function.Name)
		}
	}
	if len(names) == 0 {
		return "tool batch"
	}
	return "tools: " + strings.Join(names, ", ")
}
