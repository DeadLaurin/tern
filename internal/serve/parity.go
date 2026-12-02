package serve

import (
	"bytes"
	"fmt"
	"net/http"
	"strings"
)

func (s *Server) handleCheckpoints(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet {
		writeError(w, http.StatusMethodNotAllowed, "method not allowed")
		return
	}
	s.mu.Lock()
	store := s.Checkpoints
	s.mu.Unlock()
	if store == nil {
		writeJSON(w, http.StatusOK, map[string]any{"checkpoints": []any{}})
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"checkpoints": store.List(),
	})
}

func (s *Server) handleRewind(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		writeError(w, http.StatusMethodNotAllowed, "method not allowed")
		return
	}
	s.mu.Lock()
	store := s.Checkpoints
	s.mu.Unlock()
	if store == nil {
		writeError(w, http.StatusServiceUnavailable, "checkpoints are not available")
		return
	}
	if !s.beginBusy() {
		writeError(w, http.StatusConflict, "cannot rewind while a turn is running")
		return
	}
	defer s.endBusy()
	var req struct {
		TurnID int `json:"turn_id"`
	}
	if err := decodeJSON(r, &req); err != nil || req.TurnID <= 0 {
		writeError(w, http.StatusBadRequest, "turn_id must be a positive integer")
		return
	}
	res, err := store.RewindTo(req.TurnID)
	if err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"restored": res.Restored,
		"deleted":  res.Deleted,
	})
}

func (s *Server) handleForkSession(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		writeError(w, http.StatusMethodNotAllowed, "method not allowed")
		return
	}
	if s.Store == nil {
		writeError(w, http.StatusServiceUnavailable, "session store is not available")
		return
	}
	s.mu.Lock()
	running := s.running
	s.mu.Unlock()
	if running {
		writeError(w, http.StatusConflict, "cannot fork session while a turn is running")
		return
	}
	if !s.beginBusy() {
		writeError(w, http.StatusConflict, "cannot fork session while a turn is running")
		return
	}
	defer s.endBusy()
	var req struct {
		ID   string `json:"id"`
		Name string `json:"name"`
	}
	_ = decodeJSON(r, &req)
	srcID := strings.TrimSpace(req.ID)
	if srcID == "" {
		s.mu.Lock()
		if s.Session != nil {
			srcID = s.Session.ID()
		}
		s.mu.Unlock()
	}
	if srcID == "" {
		writeError(w, http.StatusBadRequest, "no active session to fork")
		return
	}
	forked, err := s.Store.Fork(srcID, strings.TrimSpace(req.Name))
	if err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	s.activateSession(forked)
	writeJSON(w, http.StatusOK, map[string]any{
		"id":     forked.ID(),
		"name":   forked.Name(),
		"status": s.status(),
	})
}

func (s *Server) handleDeleteSession(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		writeError(w, http.StatusMethodNotAllowed, "method not allowed")
		return
	}
	if s.Store == nil {
		writeError(w, http.StatusServiceUnavailable, "session store is not available")
		return
	}
	var req struct {
		ID string `json:"id"`
	}
	if err := decodeJSON(r, &req); err != nil || strings.TrimSpace(req.ID) == "" {
		writeError(w, http.StatusBadRequest, "session id is required")
		return
	}
	id := strings.TrimSpace(req.ID)
	if !s.beginBusy() {
		writeError(w, http.StatusConflict, "cannot delete sessions while a turn is running")
		return
	}
	defer s.endBusy()
	s.mu.Lock()
	curID := ""
	if s.Session != nil {
		curID = s.Session.ID()
	}
	s.mu.Unlock()
	if curID == id {
		writeError(w, http.StatusConflict, "cannot delete the currently active session")
		return
	}
	if err := s.Store.Delete(id); err != nil {
		writeError(w, http.StatusBadRequest, err.Error())
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"deleted": id})
}

func (s *Server) handleExport(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet {
		writeError(w, http.StatusMethodNotAllowed, "method not allowed")
		return
	}
	s.mu.Lock()
	session := s.Session
	s.mu.Unlock()
	if session == nil {
		writeError(w, http.StatusServiceUnavailable, "no active session to export")
		return
	}
	format := strings.ToLower(strings.TrimSpace(r.URL.Query().Get("format")))
	var buf bytes.Buffer
	var contentType, ext string
	if format == "html" {
		if err := session.ExportHTML(&buf); err != nil {
			writeError(w, http.StatusInternalServerError, err.Error())
			return
		}
		contentType = "text/html; charset=utf-8"
		ext = "html"
	} else {
		if err := session.ExportMarkdown(&buf); err != nil {
			writeError(w, http.StatusInternalServerError, err.Error())
			return
		}
		contentType = "text/markdown; charset=utf-8"
		ext = "md"
	}
	filename := fmt.Sprintf("tern-%s.%s", session.ID(), ext)
	w.Header().Set("Content-Type", contentType)
	w.Header().Set("Content-Disposition", fmt.Sprintf("attachment; filename=%q", filename))
	w.WriteHeader(http.StatusOK)
	_, _ = w.Write(buf.Bytes())
}

func (s *Server) handleMCP(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet {
		writeError(w, http.StatusMethodNotAllowed, "method not allowed")
		return
	}
	if s.MCP == nil {
		writeJSON(w, http.StatusOK, map[string]any{"servers": []any{}})
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"servers": s.MCP.Status(),
	})
}
