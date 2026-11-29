use std::fs as path_std_fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use tau_core::AgentJournalSnapshot;
use tau_e2e_tests::{ScenarioActionV2, ScenarioLaneV2, ScenarioV2, WatchNotificationV2};
use tau_proto::{AgentId, Event};

use super::{
    DEADLINE, DUMMY_ROLE, FAKE_PROVIDER, GateFixture, PtyProcess, SideObserver, discover_daemon,
    provider_finished_contains, wait_extensions, wait_for_dummy_role_selection,
};
use crate::pty_process::TerminalSize;

/// The public completion menu previews durable responses; the editor receives
/// the full response selected in the menu, or the newest response by default.
#[test]
fn edit_prompt_completion_previews_and_selects_durable_responses()
-> Result<(), Box<dyn std::error::Error>> {
    let older = format!("Older response\n界{}\nolder tail", "語".repeat(50));
    let newer = "Newest response\nnewer tail";
    let concurrent = "Concurrent response";
    let scenario = ScenarioV2::new(
        "edit-prompt-completion",
        vec![ScenarioLaneV2 {
            ctx_id: "edit-prompt-completion".to_owned(),
            actions: [
                ("first preview prompt", older.as_str()),
                ("second preview prompt", newer),
                ("concurrent preview prompt", concurrent),
            ]
            .into_iter()
            .map(|(prompt, response)| ScenarioActionV2::Text {
                user_text: format!("<user source=\"ui\">\n{prompt}\n</user>"),
                response: response.to_owned(),
            })
            .collect(),
        }],
    );
    let fixture = GateFixture::new(&scenario, Path::new(FAKE_PROVIDER))?;
    fixture.install_prompt_template()?;
    let captured = fixture.artifact_path("capture-editor.txt");
    let mut command = fixture.command(None);
    install_capture_editor(&fixture, &captured, &mut command)?;
    let mut term = PtyProcess::spawn(command, false, None)?;
    let deadline = Instant::now() + DEADLINE;
    let (socket, session_id) = discover_daemon(fixture.runtime_home(), None, deadline)?;
    let mut observer = SideObserver::connect(
        &socket,
        &session_id,
        fixture.artifact_path("edit-prompt-completion-observer.json"),
        deadline,
    )?;
    wait_extensions(&mut observer, deadline)?;
    wait_for_dummy_role_selection(&mut observer, deadline)?;
    term.wait_ready_to_start_role(DUMMY_ROLE, deadline)?;
    term.send_text("keep this draft")?;
    term.wait_for("keep this draft", deadline)?;
    term.send_text("\x0f")?; // Ctrl-O
    term.wait_for(
        "editor command exited with status 127; draft unchanged",
        deadline,
    )?;
    let generation = term.read_generation()?;
    term.send_text(" and keep typing")?;
    term.wait_for_frame_after(generation, deadline, |frame| {
        frame.contains("keep this draft and keep typing")
    })?;
    term.send_clear_prompt_key()?;
    term.resize(TerminalSize { rows: 24, cols: 40 })?;

    term.send_text(":prompt import template pre")?;
    term.wait_for("preview-test", deadline)?;
    term.send_text("\t\r")?;
    term.wait_for(":prompt import template preview-test", deadline)?;
    term.send_line("")?;
    term.wait_for("first preview prompt", deadline)?;
    // Submitting the import only replaces the draft. A second submission
    // sends the configured text through the normal provider path.
    term.send_line("")?;
    let terminal = observer.recv_until(deadline, |observed| {
        !observed.replay && provider_finished_contains(&observed.event, &older)
    })?;
    let Event::ProviderResponseFinished(terminal) = terminal.event else {
        unreachable!()
    };
    let agent_id = terminal.agent_id;
    let agents_dir = fixture.tau_state().join("agents");
    let older_seq = wait_for_checkpoint(&agents_dir, &agent_id, &older, deadline)?;
    let older_ref = format!("{agent_id}/{older_seq}");
    let older_preview = format!("{older_ref} Older response 界");

    term.send_text(":prompt respond ")?;
    term.wait_for(&older_preview, deadline)?;
    // Index 1 doesn't match yet. Tab must keep the empty menu interested
    // in publication rather than stranding this unchanged argument.
    let generation = term.read_generation()?;
    term.send_text("1\t")?;
    term.wait_for_frame_after(generation, deadline, |frame| {
        frame.contains(":prompt respond 1") && !frame.contains(&older_preview)
    })?;
    observer.submit_prompt(&session_id, &agent_id, "second preview prompt")?;
    let newer_seq = wait_for_checkpoint(&agents_dir, &agent_id, newer, deadline)?;
    let newer_preview = format!("{agent_id}/{newer_seq} Newest response newer tail");

    let frame = term.wait_for(&older_preview, deadline)?;
    assert!(frame.contains(":prompt respond 1"), "{frame}");
    assert!(!frame.contains(&newer_preview), "{frame}");
    term.send_backspaces(1)?;
    let frame = term.wait_for(&newer_preview, deadline)?;
    assert!(frame.contains(&older_preview));
    assert!(frame.find(&newer_preview) < frame.find(&older_preview));
    let older_row = frame
        .lines()
        .find(|line| line.starts_with(&older_preview))
        .expect("older response preview");
    assert!(older_row.ends_with('…'), "{frame}");
    assert!(!older_row.contains("older tail"), "{frame}");

    term.send_text("\t\t\r")?; // Preview and accept the older response.
    term.wait_for(&format!(":prompt respond {older_ref}"), deadline)?;

    // Relative indexes change before Enter, but the accepted selector must not.
    observer.submit_prompt(&session_id, &agent_id, "concurrent preview prompt")?;
    observer.recv_until(deadline, |observed| {
        !observed.replay && provider_finished_contains(&observed.event, concurrent)
    })?;
    term.wait_for(concurrent, deadline)?;
    wait_for_checkpoint(&agents_dir, &agent_id, concurrent, deadline)?;
    term.send_line("")?;
    term.wait_for("editor returned 1", deadline)?;
    assert_quoted_response(&captured, &older)?;
    let older_seed = path_std_fs::read(&captured)?;

    term.send_clear_prompt_key()?;
    term.send_line(":prompt respond")?;
    term.wait_for("editor returned 2", deadline)?;
    assert_quoted_response(&captured, concurrent)?;
    let latest_seed = path_std_fs::read(&captured)?;

    term.send_clear_prompt_key()?;
    let before_editor = term.raw()?.len();
    term.send_line(":prompt respond-history")?;
    term.wait_for("editor returned 3", deadline)?;
    let history = path_std_fs::read_to_string(&captured)?;
    for text in ["first preview prompt", &older, newer, concurrent] {
        assert!(history.contains(text), "{history}");
    }
    term.wait_for_raw_after(before_editor, deadline, |raw| {
        raw.windows(b"\x1b[?5522$p".len())
            .any(|bytes| bytes == b"\x1b[?5522$p")
            .then_some(())
    })?;
    term.send_text("\x1b[?5522;1$y")?;
    term.resize(TerminalSize {
        rows: 24,
        cols: 120,
    })?;

    term.send_clear_prompt_key()?;
    term.send_line(":blob export clipboard abcdef0123456789abcdef01 --unknown")?;
    term.wait_for("usage: :blob export clipboard KEY", deadline)?;
    term.send_line(":blob edit")?;
    term.wait_for("usage: :blob edit KEY", deadline)?;

    assert_prompt_clipboard(&mut term, Some(""), &latest_seed, deadline)?;
    assert_prompt_clipboard(&mut term, Some(" 2"), &older_seed, deadline)?;

    term.send_text(":prompt export clipboard 2")?;
    term.wait_for(&older_preview, deadline)?;
    term.send_text("\t\r")?;
    term.wait_for(&format!(":prompt export clipboard {older_ref}"), deadline)?;
    assert_prompt_clipboard(&mut term, None, &older_seed, deadline)?;

    let no_offer = term.raw()?.len();
    term.send_line(":prompt export clipboard invalid")?;
    term.wait_for("usage: :prompt export clipboard", deadline)?;
    term.send_line(&format!(":prompt export clipboard {agent_id}/{}", u64::MAX))?;
    term.wait_for("is not on the selected branch", deadline)?;
    assert!(!String::from_utf8_lossy(&term.raw()?[no_offer..]).contains("\x1b]5522;type=write:"));
    assert_eq!(
        path_std_fs::read_to_string(captured.with_extension("txt.count"))?,
        "3\n"
    );

    drop(observer);
    quit_with_clipboard_fence(term, deadline)?;
    fixture.require_boot_gone(session_id.as_str())?;
    fixture.complete();
    Ok(())
}

/// A production-started helper with no human prompts still offers its reply.
#[test]
fn prompt_response_selectors_include_delegated_worker_replies()
-> Result<(), Box<dyn std::error::Error>> {
    const MAIN_PROMPT: &str = "Start a helper for the prompt selector test.";
    const WORKER_PROMPT: &str = "Reply with two lines.";
    const WORKER_REPLY: &str = "Delegated response\nfull second line";
    const WORKER_PREVIEW: &str = "Delegated response full second line";
    let scenario = ScenarioV2::new(
        "delegated-prompt-selector",
        vec![
            ScenarioLaneV2 {
                ctx_id: "selector-main".to_owned(),
                actions: vec![
                    ScenarioActionV2::AgentStartCall {
                        user_text: MAIN_PROMPT.to_owned(),
                        call_id: "start-selector-worker".into(),
                        prompt: WORKER_PROMPT.to_owned(),
                        role: "deterministic-worker".to_owned(),
                    },
                    ScenarioActionV2::AgentStartResult {
                        user_text: MAIN_PROMPT.to_owned(),
                        call_id: "start-selector-worker".into(),
                        response: "Started helper.".to_owned(),
                    },
                    ScenarioActionV2::WatchNotifications {
                        notifications: vec![WatchNotificationV2::Response {
                            content: WORKER_REPLY.to_owned(),
                        }],
                        response: "Helper finished.".to_owned(),
                    },
                ],
            },
            ScenarioLaneV2 {
                ctx_id: "selector-worker".to_owned(),
                actions: vec![ScenarioActionV2::Text {
                    user_text: WORKER_PROMPT.to_owned(),
                    response: WORKER_REPLY.to_owned(),
                }],
            },
        ],
    );
    let fixture = GateFixture::new_multi_agent(&scenario, Path::new(FAKE_PROVIDER))?;
    let captured = fixture.artifact_path("capture-editor.txt");
    let mut command = fixture.command(None);
    install_capture_editor(&fixture, &captured, &mut command)?;
    let mut term = PtyProcess::spawn(command, false, None)?;
    term.resize(TerminalSize {
        rows: 24,
        cols: 120,
    })?;
    let deadline = Instant::now() + DEADLINE;
    let (socket, session_id) = discover_daemon(fixture.runtime_home(), None, deadline)?;
    let mut observer = SideObserver::connect(
        &socket,
        &session_id,
        fixture.artifact_path("delegated-selectors-observer.json"),
        deadline,
    )?;
    observer.wait_for_extension("e2e-fake-provider", deadline)?;
    observer.create_main(&session_id, "selector-main", MAIN_PROMPT)?;
    let observed = observer.recv_until(deadline, |observed| {
        !observed.replay && provider_finished_contains(&observed.event, WORKER_REPLY)
    })?;
    let Event::ProviderResponseFinished(response) = observed.event else {
        unreachable!();
    };
    assert!(matches!(
        response.originator,
        tau_proto::PromptOriginator::Extension { ref name, .. } if name.as_str() == "__harness__"
    ));
    let worker = response.agent_id;
    let agents_dir = fixture.tau_state().join("agents");
    let seq = wait_for_checkpoint(&agents_dir, &worker, WORKER_REPLY, deadline)?;
    let selector = format!("{worker}/{seq}");
    let before_switch = term.read_generation()?;
    term.send_line(&format!(":agent switch {worker}"))?;
    term.wait_for_frame_after(before_switch, deadline, |frame| {
        frame.contains("This active-auto agent is idle.")
            && frame.contains(&format!("💤 @{worker}"))
    })?;

    term.send_text(":prompt respond ")?;
    term.wait_for(WORKER_PREVIEW, deadline)?;
    term.send_text("\t\r")?;
    term.wait_for(&format!(":prompt respond {selector}"), deadline)?;
    let before_editor = term.raw()?.len();
    term.send_line("")?;
    term.wait_for("editor returned 1", deadline)?;
    assert_quoted_response(&captured, WORKER_REPLY)?;
    let seed = path_std_fs::read(&captured)?;
    term.wait_for_raw_after(before_editor, deadline, |raw| {
        raw.windows(b"\x1b[?5522$p".len())
            .any(|bytes| bytes == b"\x1b[?5522$p")
            .then_some(())
    })?;
    term.send_text("\x1b[?5522;1$y")?;
    term.send_clear_prompt_key()?;

    assert_prompt_clipboard(&mut term, Some(""), &seed, deadline)?;
    assert_prompt_clipboard(&mut term, Some(" 0"), &seed, deadline)?;
    term.send_text(":prompt export clipboard 0")?;
    term.wait_for(WORKER_PREVIEW, deadline)?;
    term.send_text("\t\r")?;
    term.wait_for(&format!(":prompt export clipboard {selector}"), deadline)?;
    assert_prompt_clipboard(&mut term, None, &seed, deadline)?;

    drop(observer);
    quit_with_clipboard_fence(term, deadline)?;
    fixture.require_boot_gone(session_id.as_str())?;
    fixture.complete();
    Ok(())
}

/// Installs an editor which captures its input and marks each successful edit.
fn install_capture_editor(
    fixture: &GateFixture,
    captured: &Path,
    command: &mut Command,
) -> Result<(), std::io::Error> {
    let editor = fixture.artifact_path("capture-editor.sh");
    path_std_fs::write(
        &editor,
        "#!/bin/sh\nIFS= read -r first_line < \"$1\"\n\
         if [ \"$first_line\" = 'keep this draft' ]; then\n\
           printf 'failed editor output\\n' > \"$1\"\n\
           exit 127\n\
         fi\n\
         count=0\n[ ! -f \"$EDIT_CAPTURE.count\" ] || read -r count < \"$EDIT_CAPTURE.count\"\n\
         count=$((count + 1))\nprintf '%s\\n' \"$count\" > \"$EDIT_CAPTURE.count\"\n\
         while IFS= read -r line; do printf '%s\\n' \"$line\"; done < \"$1\" > \"$EDIT_CAPTURE\"\n\
         printf '%s' \"$line\" >> \"$EDIT_CAPTURE\"\n\
         printf 'editor returned %s\\n' \"$count\" > \"$1\"\n",
    )?;
    path_std_fs::set_permissions(&editor, path_std_fs::Permissions::from_mode(0o700))?;
    command.env("EDITOR", &editor).env("EDIT_CAPTURE", captured);
    Ok(())
}

/// Reads a committed native write, verifies MIME and exact bytes, and sends a
/// correlated terminal acknowledgment. The command may already be in the draft.
fn assert_prompt_clipboard(
    term: &mut PtyProcess,
    argument: Option<&str>,
    expected: &[u8],
    deadline: Instant,
) -> Result<(), Box<dyn std::error::Error>> {
    let baseline = term.raw()?.len();
    if let Some(argument) = argument {
        term.send_line(&format!(":prompt export clipboard{argument}"))?;
    } else {
        term.send_line("")?;
    }
    let (id, bytes) = term.wait_for_raw_after(baseline, deadline, committed_clipboard_write)??;
    assert_eq!(
        bytes, expected,
        "clipboard payload differs from editor file"
    );

    // A new draft typed during acknowledgment remains independent of the copy.
    let generation = term.read_generation()?;
    term.send_text("unsent clipboard draft")?;
    term.send_text(&format!("\x1b]5522;type=write:id={id}:status=DONE\x1b\\"))?;
    term.wait_for_frame_after(generation, deadline, |frame| {
        frame.contains("unsent clipboard draft")
            && frame.contains("Terminal acknowledged clipboard export.")
    })?;
    term.send_clear_prompt_key()?;
    Ok(())
}

/// Decodes one raw text offer only after seeing the matching commit packet.
fn committed_clipboard_write(raw: &[u8]) -> Option<Result<(String, Vec<u8>), base64::DecodeError>> {
    let text = String::from_utf8_lossy(raw);
    let (_, write) = text.split_once("\x1b]5522;type=write:id=")?;
    let (id, packets) = write.split_once("\x1b\\")?;
    let commit = format!("\x1b]5522;type=wdata:id={id}\x1b\\");
    let (packets, _) = packets.split_once(&commit)?;
    let mime = STANDARD.encode("text/plain;charset=utf-8");
    let prefix = format!("\x1b]5522;type=wdata:id={id}:mime={mime};");
    let data = packets
        .split(&prefix)
        .skip(1)
        .map(|packet| packet.split_once("\x1b\\").expect("complete data packet").0)
        .collect::<String>();
    assert!(
        !data.is_empty(),
        "expected a nonempty UTF-8 text representation"
    );
    Some(STANDARD.decode(data).map(|bytes| (id.to_owned(), bytes)))
}

/// Completes the native clipboard handoff that guards a clean terminal exit.
fn quit_with_clipboard_fence(
    mut term: PtyProcess,
    deadline: Instant,
) -> Result<(), Box<dyn std::error::Error>> {
    let baseline = term.raw()?.len();
    term.send_line(":quit-session")?;
    let id = term.wait_for_raw_after(baseline, deadline, |raw| {
        let text = String::from_utf8_lossy(raw);
        let (_, request) = text.split_once("\x1b]5522;type=read:id=")?;
        let (id, _) = request.split_once(";Lg==\x1b\\")?;
        Some(id.to_owned())
    })?;
    term.send_text(&format!(
        "\x1b]5522;type=read:id={id}:status=OK\x1b\\\
         \x1b]5522;type=read:id={id}:status=DATA:mime=Lg==;dGV4dC9wbGFpbg==\x1b\\\
         \x1b]5522;type=read:id={id}:status=DONE\x1b\\"
    ))?;
    term.finish_exited()?;
    Ok(())
}

/// Checks the complete response, after removing the editor's Markdown quote.
fn assert_quoted_response(path: &Path, expected: &str) -> Result<(), std::io::Error> {
    let content = path_std_fs::read_to_string(path)?;
    let response = content
        .lines()
        .filter_map(|line| line.strip_prefix("> "))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(response, expected);
    Ok(())
}

/// Waits for the live journal's published checkpoint, not just the UI terminal.
fn wait_for_checkpoint(
    agents_dir: &Path,
    agent_id: &AgentId,
    response: &str,
    deadline: Instant,
) -> Result<u64, Box<dyn std::error::Error>> {
    while Instant::now() < deadline {
        if let Ok(snapshot) = AgentJournalSnapshot::capture(agents_dir, [agent_id.clone()]) {
            for record in snapshot.records(agent_id)? {
                let record = record?;
                if provider_finished_contains(&record.event, response) {
                    return Ok(record.seq.get());
                }
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Err("latest response did not reach the live journal checkpoint".into())
}
