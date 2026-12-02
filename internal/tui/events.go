package tui

import (
	"sync"
	"time"

	tea "github.com/charmbracelet/bubbletea"

	"github.com/tern-agent/tern/internal/agent"
	"github.com/tern-agent/tern/internal/subagent"
)

// Message types used internally by the model.
type (
	tickMsg       time.Time
	agentEventMsg struct {
		event  agent.Event
		turnID uint64
	}
	subagentEventMsg struct{ event subagent.Event }
	turnDoneMsg      struct {
		result *agent.TurnResult
		err    error
		turnID uint64
	}
	cmdResultMsg struct {
		text  string
		err   error
		quiet bool
	}
	approvalRequestMsg struct{ request *approvalState }
	askUserMsg         struct{ request *askState }
	editorExternalMsg  struct {
		content string
		err     error
	}
	clipboardResultMsg struct {
		chars int
		err   error
	}
)

// eventBus decouples agent goroutines from Bubble Tea's update loop. Producers
// append to an unbounded ring buffer under a mutex; a single pump goroutine
// forwards messages to the program. A slow UI therefore never blocks an agent.
//
// Consecutive streaming text/reasoning deltas are coalesced at the tail of the
// queue so a very fast provider cannot grow the queue faster than the UI drains
// it. Non-delta events are never dropped or merged.
type eventBus struct {
	mu     sync.Mutex
	cond   *sync.Cond
	buf    []tea.Msg
	head   int
	size   int
	closed bool
}

func newEventBus() *eventBus {
	b := &eventBus{}
	b.cond = sync.NewCond(&b.mu)
	return b
}

func (b *eventBus) grow(n int) {
	if n <= len(b.buf) {
		return
	}
	capacity := len(b.buf)
	if capacity < 16 {
		capacity = 16
	}
	for capacity < n {
		capacity *= 2
	}
	next := make([]tea.Msg, capacity)
	for i := 0; i < b.size; i++ {
		next[i] = b.buf[(b.head+i)%len(b.buf)]
	}
	b.buf = next
	b.head = 0
}

// Push enqueues a message. It never blocks.
func (b *eventBus) Push(msg tea.Msg) {
	if b == nil {
		return
	}
	b.mu.Lock()
	defer b.mu.Unlock()
	if b.closed {
		return
	}
	if b.coalesceLocked(msg) {
		b.cond.Signal()
		return
	}
	b.grow(b.size + 1)
	index := (b.head + b.size) % len(b.buf)
	b.buf[index] = msg
	b.size++
	b.cond.Signal()
}

// coalesceLocked merges a streaming delta into the previous delta when both
// describe the same kind of stream. It reports whether the message was merged.
func (b *eventBus) coalesceLocked(msg tea.Msg) bool {
	if b.size == 0 {
		return false
	}
	next, ok := msg.(agentEventMsg)
	if !ok || (next.event.Type != agent.EventTextDelta && next.event.Type != agent.EventReasoningDelta) {
		return false
	}
	lastIndex := (b.head + b.size - 1) % len(b.buf)
	last, ok := b.buf[lastIndex].(agentEventMsg)
	if !ok || last.event.Type != next.event.Type || last.turnID != next.turnID {
		return false
	}
	last.event.Text += next.event.Text
	b.buf[lastIndex] = last
	return true
}

// Close stops the pump. Queued messages are discarded.
func (b *eventBus) Close() {
	if b == nil {
		return
	}
	b.mu.Lock()
	b.closed = true
	b.buf = nil
	b.head = 0
	b.size = 0
	b.cond.Broadcast()
	b.mu.Unlock()
}

func (b *eventBus) pop() (tea.Msg, bool) {
	b.mu.Lock()
	defer b.mu.Unlock()
	for b.size == 0 && !b.closed {
		b.cond.Wait()
	}
	if b.closed {
		return nil, false
	}
	msg := b.buf[b.head]
	b.buf[b.head] = nil
	b.head = (b.head + 1) % len(b.buf)
	b.size--
	if b.size == 0 {
		b.head = 0
	}
	return msg, true
}

// pump forwards queued messages to p until the bus is closed.
func (b *eventBus) pump(p *tea.Program) {
	for {
		msg, ok := b.pop()
		if !ok {
			return
		}
		p.Send(msg)
	}
}
