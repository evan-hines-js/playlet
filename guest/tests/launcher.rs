use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

fn deadline(after_ms: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    (now.as_millis() + u128::from(after_ms)).to_string()
}

fn launcher(envelope: Value) -> std::process::Child {
    let mut child = Command::new(env!("CARGO_BIN_EXE_playlet-task"))
        .arg(deadline(30_000))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{envelope}").unwrap();
    child
}

fn image() -> String {
    format!("test@sha256:{}", "a".repeat(64))
}

fn input(script: &str) -> Value {
    json!({"task_id":"attempt","input":{"variables":null,"progress":"forwarded",
        "task":{"handle":"example","image":image(),"program":"sh","args":["-c",script],"workdir":"/bin","env":{"PATH":"."}}}})
}

fn report(line: &str) -> Value {
    serde_json::from_str(line.strip_prefix("PLAYLET_RESULT ").unwrap()).unwrap()
}

#[test]
fn child_runs_in_image_directory_with_live_progress_and_separate_output() {
    let mut child = launcher(input("echo live >&3; /bin/cat; echo warning >&2; exit 7"));
    let mut lines = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(Result::unwrap);
    assert_eq!(lines.next().unwrap(), "PLAYLET_STARTED");
    assert_eq!(lines.next().unwrap(), "PLAYLET_PROGRESS live");
    let r = report(&lines.next().unwrap());
    assert_eq!(r["status"], "failure");
    assert_eq!(
        r["outputs"],
        json!({"exit_code":"7","image":image(),"handle":"example","stdout":"null","stderr":"warning\n"})
    );
    assert!(lines.next().is_none() && child.wait().unwrap().success());
}

#[test]
fn drains_large_output_and_preserves_signal_failure() {
    let mut envelope = input(
        "while IFS= read -r s; do :; done; i=0; while [ $i -lt 2048 ]; do printf 1234567890123456; i=$((i+1)); done; kill -TERM $$",
    );
    envelope["input"]["variables"] = json!("a".repeat(128 * 1024));
    let output = launcher(envelope).wait_with_output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    let r = report(text.lines().last().unwrap());
    assert_eq!(r["status"], "failure");
    assert_eq!(r["outputs"]["exit_code"], "-1");
    let captured = r["outputs"]["stdout"]
        .as_str()
        .unwrap()
        .strip_suffix("… [truncated]")
        .unwrap();
    assert_eq!(captured.len(), 16384);
}

#[test]
fn missing_executable_fails_without_a_started_frame() {
    let mut envelope = input("");
    envelope["input"]["task"]["program"] = json!("/no-such-playlet-test-program");
    let output = launcher(envelope).wait_with_output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(report(text.trim())["outputs"]["exit_code"], "-1");
    assert!(output.status.success());
}

#[test]
fn invalid_checkpoint_never_reports_a_successful_task() {
    let mut envelope = input("exit 0");
    envelope["input"]["workspace"] = json!({"restore":"invalid!"});
    let output = launcher(envelope).wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

#[test]
fn only_image_input_can_carry_a_workspace() {
    let mut envelope = input("exit 0");
    envelope["checkpoint"] = json!({"restore":"b2xk"});
    let output = launcher(envelope).wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

#[test]
fn descendant_holding_pipes_cannot_block_final_report() {
    let started = std::time::Instant::now();
    let output = launcher(input("/bin/sleep 12 & echo done"))
        .wait_with_output()
        .unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    let text = String::from_utf8(output.stdout).unwrap();
    let r = report(text.lines().last().unwrap());
    assert_eq!(r["status"], "failure");
    assert_eq!(r["outputs"]["stdout"], "done\n");
}

#[test]
fn trailing_input_is_refused_before_starting_a_child() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_playlet-task"))
        .arg(deadline(30_000))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{} true", input("echo ran")).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

#[tokio::test]
async fn lost_attach_expires_while_waiting_for_input() {
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_playlet-task"))
        .arg(deadline(300))
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let open_pipe = child.stdin.take().unwrap();
    let output = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    drop(open_pipe);
}

#[test]
fn deadline_stops_the_running_command_group_without_a_host() {
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let mut envelope = input("(echo ready > ready; /bin/sleep 2; echo late > marker) & wait");
    envelope["input"]["task"]["workdir"] = json!(dir.path());
    envelope["input"]["task"]["program"] = json!("/bin/sh");
    let mut child = Command::new(env!("CARGO_BIN_EXE_playlet-task"))
        .arg(deadline(1000))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{envelope}").unwrap();
    let started = Instant::now();
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        "PLAYLET_STARTED"
    );
    assert!(!output.status.success());
    assert!(dir.path().join("ready").exists());
    // Observe the side effect after a surviving grandchild would have written it.
    std::thread::sleep(Duration::from_secs(3).saturating_sub(started.elapsed()));
    assert!(!dir.path().join("marker").exists());
}

#[test]
fn a_complete_frame_runs_while_the_attachment_is_open() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_playlet-task"))
        .arg(deadline(30_000))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut attachment = child.stdin.take().unwrap();
    writeln!(attachment, "{}", input("echo complete")).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let _ = tx.send(
            BufReader::new(stdout)
                .lines()
                .collect::<Result<Vec<_>, _>>(),
        );
    });
    let result = rx.recv_timeout(std::time::Duration::from_secs(5));
    drop(attachment);
    if result.is_err() {
        let _ = child.kill();
    }
    reader.join().unwrap();
    assert!(child.wait().unwrap().success());
    let lines = result.unwrap().unwrap();
    assert_eq!(
        report(lines.last().unwrap())["outputs"]["stdout"],
        "complete\n"
    );
}
