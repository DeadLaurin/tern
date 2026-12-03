//! Ported security and integration tests from `internal/permission`
//! (`permission_test.go`, `security_test.go`).
//!
//! These exercise the public API end to end, including the filesystem-dependent
//! containment checks that need real symlinks and temporary workspaces.

use std::fs;
use std::path::{Path, PathBuf};

use tempfile::TempDir;
use tern_permission::{
    CheckRequest, DecisionKind, Engine, Mode, Policy, is_protected_target,
    is_read_only_bash_command, unified_diff,
};

fn engine(mode: Mode, work_dir: &Path) -> Engine {
    Engine::new(Policy {
        mode,
        work_dir: Some(work_dir.to_path_buf()),
        ..Policy::default()
    })
}

fn str_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(unix)]
fn symlink(target: impl AsRef<Path>, link: impl AsRef<Path>) {
    std::os::unix::fs::symlink(target, link).expect("symlink");
}

#[cfg(unix)]
#[test]
fn workspace_symlink_containment() {
    let root = TempDir::new().unwrap();
    let workspace = root.path().join("ws");
    let outside = root.path().join("outside");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&outside).unwrap();
    symlink(&outside, workspace.join("escape"));

    let evaluator = engine(Mode::AutoEdit, &workspace);
    for path in [
        "escape/new.txt".to_string(),
        str_path(&workspace.join("escape").join("new.txt")),
    ] {
        let decision = evaluator.check(
            &CheckRequest::new("write")
                .with_path(path.clone())
                .in_work_dir(&workspace),
        );
        assert!(
            !decision.is_allow(),
            "auto-edit allowed write through escaping symlink {path:?}: {decision}"
        );
    }

    let inside = workspace.join("inside.txt");
    let decision = evaluator.check(
        &CheckRequest::new("write")
            .with_path(str_path(&inside))
            .in_work_dir(&workspace),
    );
    assert!(
        decision.is_allow(),
        "auto-edit should allow a normal workspace file: {decision}"
    );
}

#[cfg(unix)]
#[test]
fn workspace_symlink_dot_dot_containment() {
    let root = TempDir::new().unwrap();
    let workspace = root.path().join("ws");
    let outside = root.path().join("outside");
    let sibling = root.path().join("sibling");
    for dir in [&workspace, &outside, &sibling] {
        fs::create_dir_all(dir).unwrap();
    }
    symlink(&outside, workspace.join("escape"));

    let evaluator = engine(Mode::AutoEdit, &workspace);
    for path in [
        "escape/../sibling/evil.txt".to_string(),
        str_path(
            &workspace
                .join("escape")
                .join("..")
                .join("sibling")
                .join("evil.txt"),
        ),
    ] {
        let decision = evaluator.check(
            &CheckRequest::new("write")
                .with_path(path.clone())
                .in_work_dir(&workspace),
        );
        assert!(
            !decision.is_allow(),
            "auto-edit allowed write through symlink/.. escape {path:?}: {decision}"
        );
    }
}

#[cfg(unix)]
#[test]
fn sensitive_write_through_symlink() {
    let root = TempDir::new().unwrap();
    let workspace = root.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    symlink("/etc/passwd", workspace.join("passwd-link"));
    symlink("/etc", workspace.join("etc-dir"));

    let evaluator = engine(Mode::Yolo, &workspace);
    for path in ["passwd-link", "etc-dir/passwd", "etc-dir/../etc/passwd"] {
        let decision = evaluator.check(
            &CheckRequest::new("write")
                .with_path(path)
                .in_work_dir(&workspace),
        );
        assert!(decision.is_deny(), "write to {path:?}: {decision}");
    }
}

#[cfg(unix)]
#[test]
fn protected_target_symlink_dot_dot() {
    let root = TempDir::new().unwrap();
    let link = root.path().join("etclink");
    symlink("/etc", &link);
    let path = link
        .join("..")
        .join("etc")
        .join("passwd")
        .to_string_lossy()
        .into_owned();
    assert!(
        is_protected_target(&path),
        "is_protected_target({path:?}) should be true"
    );
}

#[test]
fn sensitive_path_case_folding_on_case_insensitive_platforms() {
    if !cfg!(any(target_os = "macos", target_os = "windows")) {
        return;
    }
    let workspace = TempDir::new().unwrap();
    let evaluator = engine(Mode::Yolo, workspace.path());
    let mut cases = vec!["/ETC/passwd"];
    if cfg!(target_os = "macos") {
        cases.push("/Private/etc/passwd");
    }
    for path in cases {
        let decision = evaluator.check(&CheckRequest::new("write").with_path(path));
        assert!(decision.is_deny(), "write to {path:?}: {decision}");
    }
}

#[test]
fn read_only_commands_never_mutate() {
    // A representative cross-section of the allow and deny lists, exercised
    // through the public helper.
    for command in [
        "git status",
        "ls -la",
        "go list ./...",
        "env",
        "sed -n '1,10p' f",
    ] {
        assert!(is_read_only_bash_command(command), "{command:?}");
    }
    for command in [
        "rm -rf /tmp/x",
        "sudo ls",
        "cat a > b",
        "echo $(id)",
        "git push",
        "go test ./...",
        "sed -i 's/a/b/' f",
    ] {
        assert!(!is_read_only_bash_command(command), "{command:?}");
    }
}

#[test]
fn engine_and_helpers_are_concurrent() {
    let workspace = TempDir::new().unwrap();
    let evaluator = std::sync::Arc::new(engine(Mode::Yolo, workspace.path()));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let evaluator = std::sync::Arc::clone(&evaluator);
        handles.push(std::thread::spawn(move || {
            for _ in 0..50 {
                let _ = evaluator.check(&CheckRequest::new("write").with_path("a.rs"));
                let _ = evaluator.check(&CheckRequest::new("bash").with_command("git status"));
                assert!(is_read_only_bash_command("git status"));
                assert!(!unified_diff("a", "x\n", "y\n").is_empty());
                evaluator.allow_for_session(&CheckRequest::new("bash").with_command("ls"));
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
}

#[test]
fn malformed_input_never_panics_or_hangs() {
    let inputs = [
        "",
        " ",
        ";",
        "&&",
        "||",
        "|",
        "&",
        "(",
        ")",
        "{",
        "}",
        "((((",
        "))))",
        "'",
        "\"",
        "`",
        "$",
        "$(",
        "${",
        "$((",
        "<",
        ">",
        "<<",
        ">&",
        "a >",
        "a <",
        "a |",
        "a &&",
        "(((((((((((((((((((((",
        "$($($($($($($($($($($(",
        "echo {a,b",
        "echo {",
        "echo }",
        "a{b{c,d}e,f}",
        "cat <(",
        "cat >(",
        "\\",
        "\\\n",
        "#",
        "if",
        "fi",
        "for",
        "case",
        "function",
        "f()",
        "f() {",
        "echo 'unterminated",
        "echo \"unterminated",
        "echo $(unterminated",
        "\u{1f600} $(id)",
    ];

    for input in inputs {
        let analysis = tern_permission::analyze_shell(input);
        let _ = tern_permission::command_texts_for_deny(input);
        let _ = tern_permission::allow_command_texts(input);
        let _ = tern_permission::shell_segments(input);
        let _ = is_read_only_bash_command(input);
        let _ = tern_permission::default_bash_deny_reason(input);
        if let Ok(analysis) = analysis {
            for command in &analysis.commands {
                let _ = command.text();
            }
        }
        // Text helpers must not panic on arbitrary bytes either.
        let _ = unified_diff(input, input, "other\n");
    }
}

#[test]
fn default_engine_matches_default_policy() {
    let policy = Policy::default();
    assert_eq!(policy.mode, Mode::Ask);
    assert_eq!(policy.web, tern_permission::WebPolicy::Ask);
    assert!(!policy.disable_default_deny);

    let evaluator = Engine::default();
    let decision = evaluator.check(&CheckRequest::new("bash").with_command("npm install"));
    assert_eq!(decision.kind(), DecisionKind::Ask);
}

#[test]
fn workspace_paths_are_resolved_against_the_policy() {
    let workspace: PathBuf = TempDir::new().unwrap().path().to_path_buf();
    let evaluator = Engine::new(Policy {
        mode: Mode::AutoEdit,
        work_dir: Some(workspace.clone()),
        ..Policy::default()
    });
    let inside = workspace.join("src").join("main.rs");
    let decision = evaluator.check(&CheckRequest::new("write").with_path(str_path(&inside)));
    assert!(decision.is_allow(), "{decision}");

    let outside = PathBuf::from("/tmp/elsewhere.rs");
    let decision = evaluator.check(&CheckRequest::new("write").with_path(str_path(&outside)));
    assert_eq!(decision.kind(), DecisionKind::Ask);
}
