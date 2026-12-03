#![forbid(unsafe_code)]

use std::process::{Command, Stdio};

fn run_self_test(command: &str, expected_stdout: &[u8]) {
    let directory = tempfile::tempdir().expect("isolated command working directory");
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg(command)
        .current_dir(directory.path())
        .stdin(Stdio::null())
        .output()
        .expect("start the actual xtask binary");
    assert!(
        output.status.success(),
        "{command} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, expected_stdout);
    assert!(output.stderr.is_empty());
}

#[test]
fn advisory_command_executes_the_complete_offline_snapshot_and_process_suite() {
    run_self_test("advisory-snapshot-self-test", b"");
}

#[test]
fn bounded_process_command_executes_deadline_tree_output_and_environment_faults() {
    run_self_test(
        "bounded-process-self-test",
        b"bounded process self-test: ok\n",
    );
}

#[test]
fn artifact_command_executes_filesystem_archive_and_preflight_faults() {
    run_self_test(
        "safe-artifact-io-self-test",
        b"safe artifact I/O self-test: ok\n",
    );
}

#[test]
fn native_bindgen_requires_unformatted_generation_a_new_output_and_a_library() {
    let directory = tempfile::tempdir().expect("isolated bindgen working directory");
    let missing_library = directory.path().join("missing.dylib");
    let destination = directory.path().join("generated");
    let invoke = |language: &str, no_format: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_radroots_ffi_bindgen"));
        command
            .args(["generate", "--library"])
            .arg(&missing_library)
            .args(["--language", language, "--out-dir"])
            .arg(&destination)
            .current_dir(directory.path())
            .stdin(Stdio::null());
        if no_format {
            command.arg("--no-format");
        }
        command
            .output()
            .expect("start the actual native binding generator")
    };

    let formatted = invoke("swift", false);
    assert!(!formatted.status.success());
    assert!(
        String::from_utf8_lossy(&formatted.stderr)
            .contains("source-owned generation requires --no-format")
    );
    assert!(!destination.exists());

    for language in ["swift", "kotlin"] {
        let missing_input = invoke(language, true);
        assert!(!missing_input.status.success(), "{language}");
        assert!(!missing_input.stderr.is_empty());
        assert!(!destination.exists(), "{language}");
    }

    std::fs::create_dir(&destination).expect("existing generation destination");
    let previous = destination.join("previous");
    std::fs::write(&previous, b"retain existing bindings").expect("existing artifact");
    let existing = invoke("kotlin", true);
    assert!(!existing.status.success());
    assert!(String::from_utf8_lossy(&existing.stderr).contains("output directory must be new"));
    assert_eq!(
        std::fs::read(previous).unwrap(),
        b"retain existing bindings"
    );
}
