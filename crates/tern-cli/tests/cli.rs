//! End-to-end tests for the `tern` binary.
//!
//! Every test runs the real executable with private `TERN_CONFIG_DIR` and
//! `TERN_DATA_DIR` values, so no test touches the developer's own tern state.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::thread;

use tempfile::TempDir;

struct TestEnv {
    _root: TempDir,
    work: PathBuf,
    config: PathBuf,
    data: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let root = TempDir::new().expect("temp dir");
        let work = root.path().join("work");
        let config = root.path().join("tern-config");
        let data = root.path().join("tern-data");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        Self {
            _root: root,
            work,
            config,
            data,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tern"));
        command
            .args(args)
            .current_dir(&self.work)
            .env("HOME", self._root.path())
            .env("USERPROFILE", self._root.path())
            .env("TERN_CONFIG_DIR", &self.config)
            .env("TERN_DATA_DIR", &self.data)
            .env("NO_COLOR", "1")
            .env_remove("TERN_MODEL")
            .env_remove("TERN_BASE_URL")
            .env_remove("TERN_PROVIDER")
            .env_remove("TERN_PERMISSION_MODE")
            .env_remove("TERN_WEB_PERMISSION")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run tern")
    }

    fn run_stdin(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .spawn()
            .expect("spawn tern");
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(stdin.as_bytes())
            .expect("write stdin");
        child.wait_with_output().expect("wait for tern")
    }

    fn write_config(&self, body: &str) {
        std::fs::write(self.config.join("config.toml"), body).unwrap();
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_ok(output: &Output) {
    assert!(
        output.status.success(),
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout(output),
        stderr(output)
    );
}

/// Starts a one-request OpenAI-compatible SSE server and returns its base URL.
fn spawn_sse_server(text: &'static str) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let address = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request_line = String::new();
        let _ = reader.read_line(&mut request_line);
        let mut content_length: usize = 0;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) == 0 {
                break;
            }
            if header == "\r\n" || header == "\n" {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.trim().eq_ignore_ascii_case("content-length")
            {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
        // Drain the request body before responding so Windows Winsock does not
        // emit TCP RST when the socket closes with unread client bytes.
        if content_length > 0 {
            let mut sink = vec![0u8; content_length];
            let _ = reader.read_exact(&mut sink);
        }
        let body = format!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{text}\"}}}}]}}\n\n\
             data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}}}\n\n\
             data: [DONE]\n\n"
        );
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
        let _ = stream.shutdown(Shutdown::Write);
        let mut eof = [0u8; 64];
        let _ = reader.read(&mut eof);
    });
    (format!("http://{address}"), handle)
}

#[test]
fn version_and_help_work() {
    let env = TestEnv::new();

    let output = env.run(&["--version"]);
    assert_ok(&output);
    assert_eq!(
        stdout(&output).trim(),
        format!("tern {}", env!("CARGO_PKG_VERSION"))
    );

    let output = env.run(&["--help"]);
    assert_ok(&output);
    let help = stdout(&output);
    for wanted in [
        "Usage: tern",
        "--base-url",
        "--output-format",
        "serve",
        "acp",
        "doctor",
        "sessions",
        "uninstall",
    ] {
        assert!(help.contains(wanted), "help missing {wanted:?}:\n{help}");
    }
}

#[test]
fn config_redacts_the_api_key_and_merges_values() {
    let env = TestEnv::new();
    env.write_config("permission_mode = \"auto-edit\"\n");
    let mut command = env.command(&["config", "--model", "deepseek-v4-pro"]);
    command.env("DEEPSEEK_API_KEY", "sk-super-secret-integration");
    let output = command.output().unwrap();
    assert_ok(&output);
    let text = stdout(&output);
    assert!(text.contains("api_key = \"[set]\""), "{text}");
    assert!(!text.contains("sk-super-secret-integration"), "{text}");
    assert!(text.contains("permission_mode = \"auto-edit\""), "{text}");
    assert!(text.contains("model = \"deepseek-v4-pro\""), "{text}");
}

#[test]
fn providers_and_commands_emit_json() {
    let env = TestEnv::new();
    std::fs::create_dir_all(env.config.join("skills")).unwrap();
    std::fs::create_dir_all(env.work.join(".tern/commands")).unwrap();
    std::fs::write(
        env.work.join(".tern/commands/deploy.md"),
        "---\ndescription: deploy it\n---\nDeploy $ARGUMENTS\n",
    )
    .unwrap();

    let output = env.run(&["providers", "--json"]);
    assert_ok(&output);
    let rows: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let rows = rows.as_array().unwrap();
    assert!(rows.iter().any(|row| row["name"] == "deepseek"));
    assert!(rows.iter().any(|row| row["name"] == "ollama"));

    let output = env.run(&["commands", "--json"]);
    assert_ok(&output);
    let commands: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let commands = commands.as_array().unwrap();
    assert!(commands.iter().any(|row| row["name"] == "help"));
    assert!(commands.iter().any(|row| row["name"] == "deploy"));
}

#[test]
fn providers_no_longer_expose_cli_subscriptions() {
    let env = TestEnv::new();

    let output = env.run(&["providers", "status"]);
    assert!(!output.status.success(), "providers status must not exist");

    let output = env.run(&["providers", "install", "codex"]);
    assert!(!output.status.success(), "providers install must not exist");

    let output = env.run(&["providers", "login", "codex"]);
    assert!(!output.status.success(), "providers login must not exist");

    let output = env.run(&["accounts", "login", "codex", "work"]);
    assert!(!output.status.success(), "accounts login must not exist");

    let output = env.run(&["providers"]);
    assert_ok(&output);
    let text = stdout(&output);
    assert!(text.contains("API Providers"), "{text}");
    assert!(text.contains("Local LLMs"), "{text}");
    assert!(!text.contains("CLI Subscriptions"), "{text}");
}

#[test]
fn providers_logout_forgets_a_stored_key() {
    let env = TestEnv::new();
    let output = env.run(&[
        "auth",
        "login",
        "--provider",
        "deepseek",
        "--key",
        "sk-test",
    ]);
    assert_ok(&output);

    let output = env.run(&["providers", "logout", "deepseek"]);
    assert_ok(&output);
    assert!(stdout(&output).contains("Removed"), "{}", stdout(&output));
}

#[test]
fn doctor_json_is_secret_free_and_counts_workspace_items() {
    let env = TestEnv::new();
    std::fs::write(env.work.join("main.rs"), "fn main() {}\n").unwrap();
    std::fs::create_dir_all(env.config.join("skills")).unwrap();
    std::fs::write(
        env.config.join("skills/demo.md"),
        "---\nname: demo\ndescription: demo\n---\nbody\n",
    )
    .unwrap();
    std::fs::write(
        env.config.join("hooks.toml"),
        "[[hooks]]\nevent = \"session_start\"\ncommand = \"echo hi\"\n",
    )
    .unwrap();
    std::fs::write(
        env.config.join("mcp.toml"),
        "[[servers]]\nname = \"demo\"\ncommand = \"demo-server\"\n",
    )
    .unwrap();
    let mut command = env.command(&["doctor", "--json"]);
    command.env("DEEPSEEK_API_KEY", "sk-do-not-leak");
    let output = command.output().unwrap();
    assert_ok(&output);
    let text = stdout(&output);
    assert!(!text.contains("sk-do-not-leak"), "{text}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["api_key"], "[set]");
    assert!(report["workspace"]["repo_files"].as_u64().unwrap() >= 1);
    assert_eq!(report["workspace"]["skills"], 1);
    assert_eq!(report["workspace"]["hooks"], 1);
    assert_eq!(report["workspace"]["mcp_servers"], 1);
}

#[test]
fn theme_and_trust_round_trip() {
    let env = TestEnv::new();

    let output = env.run(&["theme", "path"]);
    assert_ok(&output);
    assert!(stdout(&output).trim().ends_with("theme.css"));

    let output = env.run(&["theme", "init", "--light"]);
    assert_ok(&output);
    assert!(env.config.join("theme.css").exists());

    let output = env.run(&["theme", "check", "--json"]);
    assert_ok(&output);
    let status: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(status["custom"], true);

    let work = env.work.display().to_string();
    let output = env.run(&["trust", &work]);
    assert_ok(&output);
    assert!(stdout(&output).contains("Trusted workspace"));

    let output = env.run(&["trust", "list"]);
    assert_ok(&output);
    let list_out = stdout(&output);
    let canonical_work = std::fs::canonicalize(&env.work)
        .unwrap_or_else(|_| env.work.clone())
        .display()
        .to_string();
    assert!(
        list_out.contains(&work) || list_out.contains(&canonical_work),
        "{list_out}"
    );

    let output = env.run(&["untrust", &work]);
    assert_ok(&output);
    let output = env.run(&["trust", "list"]);
    assert_ok(&output);
    assert!(stdout(&output).contains("No trusted workspaces"));
}

#[test]
fn sessions_stats_and_auth_commands() {
    let env = TestEnv::new();

    let output = env.run(&["sessions", "--json"]);
    assert_ok(&output);
    let sessions: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(sessions.as_array().unwrap().len(), 0);

    let output = env.run(&["stats", "--json"]);
    assert_ok(&output);
    let stats: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(stats["session_count"], 0);

    let output = env.run(&["auth", "login", "--key", "sk-integration-key"]);
    assert_ok(&output);
    let output = env.run(&["auth", "status"]);
    assert_ok(&output);
    assert!(stdout(&output).contains("api_key:  [set]"));
    assert!(!stdout(&output).contains("sk-integration-key"));

    let output = env.run(&["auth", "logout"]);
    assert_ok(&output);
    let output = env.run(&["auth", "status"]);
    assert_ok(&output);
    assert!(stdout(&output).contains("api_key:  [not set]"));
}

#[test]
fn print_mode_streams_text_from_an_openai_compatible_server() {
    let env = TestEnv::new();
    let (base_url, server) = spawn_sse_server("hello integration");
    let output = env.run(&[
        "-p",
        "say hi",
        "--base-url",
        &base_url,
        "--local",
        "--permission",
        "yolo",
    ]);
    let _ = server.join();
    assert_ok(&output);
    assert_eq!(stdout(&output), "hello integration\n");
}

#[test]
fn print_mode_combines_stdin_and_prompt() {
    let env = TestEnv::new();
    let (base_url, server) = spawn_sse_server("combined");
    let output = env.run_stdin(
        &[
            "-p",
            "say hi",
            "--base-url",
            &base_url,
            "--local",
            "--permission",
            "yolo",
        ],
        "piped context",
    );
    let _ = server.join();
    assert_ok(&output);
    assert_eq!(stdout(&output), "combined\n");
}

#[test]
fn print_mode_json_output_formats() {
    let env = TestEnv::new();

    let (base_url, server) = spawn_sse_server("json hello");
    let output = env.run(&[
        "-p",
        "hi",
        "--base-url",
        &base_url,
        "--local",
        "--output-format",
        "json",
    ]);
    let _ = server.join();
    assert_ok(&output);
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["text"], "json hello");

    let (base_url, server) = spawn_sse_server("stream hello");
    let output = env.run(&["-p", "hi", "--base-url", &base_url, "--local", "--json"]);
    let _ = server.join();
    assert_ok(&output);
    let text = stdout(&output);
    let events: Vec<serde_json::Value> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("NDJSON event"))
        .collect();
    assert!(events.iter().any(|event| event["type"] == "text_delta"));
    assert!(events.iter().any(|event| event["type"] == "turn_end"));
}

#[test]
fn print_mode_errors_are_reported_with_exit_codes() {
    let env = TestEnv::new();

    let output = env.run(&["--print"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("no prompt provided"));

    let output = env.run(&["-p", "x", "--output-format", "bogus"]);
    assert_eq!(output.status.code(), Some(2));

    let output = env.run(&["--permission", "bogus", "-p", "x", "--local"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("permission_mode"));
}

#[test]
fn serve_help_and_acp_help_are_clean() {
    let env = TestEnv::new();
    for args in [
        vec!["serve", "--help"],
        vec!["acp", "--help"],
        vec!["update", "--help"],
        vec!["uninstall", "--help"],
    ] {
        let output = env.run(&args);
        assert_ok(&output);
        assert!(stdout(&output).contains("Usage:"), "{args:?}");
    }
}

#[test]
fn uninstall_dry_run_reports_without_deleting() {
    let env = TestEnv::new();
    std::fs::write(env.config.join("config.toml"), "model = \"test\"\n").unwrap();
    let output = env.run(&["uninstall", "--dry-run", "--purge"]);
    assert_ok(&output);
    let text = stdout(&output);
    assert!(text.contains("tern uninstall will remove:"), "{text}");
    assert!(text.contains("Dry run: no changes were made."), "{text}");
    assert!(env.config.join("config.toml").exists());
}

#[test]
fn policy_reports_deny_rules() {
    let env = TestEnv::new();
    env.write_config("permission_mode = \"plan\"\nweb_permission = \"deny\"\n");
    let output = env.run(&["policy"]);
    assert_ok(&output);
    let text = stdout(&output);
    assert!(text.contains("Permission mode: plan"), "{text}");
    assert!(text.contains("Web policy:      deny"), "{text}");
    assert!(text.contains("rm -rf /"), "{text}");
    assert!(text.contains("~/.ssh/*"), "{text}");
}

#[test]
fn log_without_a_session_is_friendly() {
    let env = TestEnv::new();
    let output = env.run(&["log"]);
    assert_ok(&output);
    assert!(stdout(&output).contains("No sessions found"));
}

#[test]
fn completions_emit_scripts_for_every_supported_shell() {
    let env = TestEnv::new();

    for (shell, marker) in [
        ("bash", "_tern()"),
        ("zsh", "#compdef tern"),
        ("fish", "complete -c tern"),
        ("powershell", "Register-ArgumentCompleter"),
    ] {
        let output = env.run(&["completions", shell]);
        assert_ok(&output);
        let script = stdout(&output);
        assert!(
            script.contains("tern"),
            "{shell} completion does not mention tern:\n{script}"
        );
        assert!(
            script.contains(marker),
            "{shell} completion missing {marker:?}:\n{script}"
        );
        // Sanity: the script should be more than a couple of lines.
        assert!(script.lines().count() > 5, "{shell} completion too short");
    }
}

#[test]
fn completions_has_a_completion_alias() {
    let env = TestEnv::new();
    let output = env.run(&["completion", "bash"]);
    assert_ok(&output);
    assert!(stdout(&output).contains("tern"));
}
