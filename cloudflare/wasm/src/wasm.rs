//! `wasm-bindgen` bindings exposing [`TernEngine`] to JavaScript / TypeScript.

use wasm_bindgen::prelude::*;

use crate::agent::TernEngine;

fn to_js_err(err: String) -> JsValue {
    JsValue::from_str(&err)
}

/// Browser-callable wrapper around [`TernEngine`].
#[wasm_bindgen]
pub struct TernWasmEngine {
    inner: TernEngine,
}

#[wasm_bindgen]
impl TernWasmEngine {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self {
            inner: TernEngine::new(),
        }
    }

    pub fn default_theme_css(base: &str) -> String {
        TernEngine::default_theme_css(base)
    }

    pub fn version() -> String {
        TernEngine::version()
    }

    pub fn providers_json() -> String {
        TernEngine::providers_json()
    }

    pub fn starter_templates_json() -> String {
        TernEngine::starter_templates_json()
    }

    pub fn slash_commands_json() -> String {
        TernEngine::slash_commands_json()
    }

    pub fn set_config(&mut self, json: &str) -> Result<String, JsValue> {
        self.inner.set_config(json).map_err(to_js_err)
    }

    pub fn status_json(&self) -> String {
        self.inner.status_json()
    }

    pub fn load_template(&mut self, id: &str) -> Result<String, JsValue> {
        self.inner.load_template(id).map_err(to_js_err)
    }

    pub fn import_files_json(&mut self, json: &str, replace: bool) -> Result<String, JsValue> {
        self.inner
            .import_files_json(json, replace)
            .map_err(to_js_err)
    }

    pub fn export_files_json(&self) -> String {
        self.inner.export_files_json()
    }

    pub fn export_workspace_zip(&self) -> Result<Vec<u8>, JsValue> {
        self.inner.export_workspace_zip().map_err(to_js_err)
    }

    pub fn list_files_json(&self) -> String {
        self.inner.list_files_json()
    }

    pub fn read_file(&self, path: &str) -> Result<String, JsValue> {
        self.inner.read_file(path).map_err(to_js_err)
    }

    pub fn write_file(&mut self, path: &str, content: &str) -> Result<String, JsValue> {
        self.inner.write_file(path, content).map_err(to_js_err)
    }

    pub fn delete_file(&mut self, path: &str) -> Result<bool, JsValue> {
        self.inner.delete_file(path).map_err(to_js_err)
    }

    pub fn workspace_diff(&self, path: &str) -> Result<String, JsValue> {
        self.inner.workspace_diff(path).map_err(to_js_err)
    }

    pub fn begin_user_turn(&mut self, text: &str, images_json: &str) -> Result<String, JsValue> {
        self.inner
            .begin_user_turn(text, images_json)
            .map_err(to_js_err)
    }

    pub fn next_step_request_json(&mut self) -> Result<String, JsValue> {
        self.inner.next_step_request_json().map_err(to_js_err)
    }

    pub fn feed_sse_chunk(&mut self, chunk: &str) -> Result<String, JsValue> {
        self.inner.feed_sse_chunk(chunk).map_err(to_js_err)
    }

    pub fn finish_stream(&mut self) -> Result<String, JsValue> {
        self.inner.finish_stream().map_err(to_js_err)
    }

    pub fn execute_tool_call(
        &mut self,
        call_id: &str,
        name: &str,
        arguments_json: &str,
        approved: bool,
    ) -> Result<String, JsValue> {
        self.inner
            .execute_tool_call(call_id, name, arguments_json, approved)
            .map_err(to_js_err)
    }

    pub fn record_tool_result(
        &mut self,
        call_id: &str,
        name: &str,
        output: &str,
        is_error: bool,
    ) -> Result<String, JsValue> {
        self.inner
            .record_tool_result(call_id, name, output, is_error)
            .map_err(to_js_err)
    }

    pub fn history_json(&self) -> String {
        self.inner.history_json()
    }

    pub fn compact_now(&mut self) -> String {
        self.inner.compact_now()
    }

    pub fn clear_history(&mut self) -> String {
        self.inner.clear_history()
    }

    pub fn rewind_to_checkpoint(&mut self, id: &str) -> Result<String, JsValue> {
        self.inner.rewind_to_checkpoint(id).map_err(to_js_err)
    }

    pub fn undo_last_turn(&mut self) -> Result<String, JsValue> {
        self.inner.undo_last_turn().map_err(to_js_err)
    }

    pub fn export_session(&self, format: &str) -> Result<String, JsValue> {
        self.inner.export_session(format).map_err(to_js_err)
    }

    pub fn save_state_json(&self) -> Result<String, JsValue> {
        self.inner.save_state_json().map_err(to_js_err)
    }

    pub fn load_state_json(&mut self, json: &str) -> Result<String, JsValue> {
        self.inner.load_state_json(json).map_err(to_js_err)
    }
}

impl Default for TernWasmEngine {
    fn default() -> Self {
        Self::new()
    }
}
