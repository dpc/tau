use std::fs as path_std_fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use tau_core::AgentJournalSnapshot;
use tau_e2e_tests::{ScenarioActionV2, ScenarioLaneV2, ScenarioV2};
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
                user_text: format!("<user source=\"ui\">{prompt}</user>"),
                response: response.to_owned(),
            })
            .collect(),
        }],
    );
    let fixture = GateFixture::new(&scenario, Path::new(FAKE_PROVIDER))?;
    fixture.install_prompt_template()?;
    let editor = fixture.artifact_path("capture-editor.sh");
    let captured = fixture.artifact_path("capture-editor.txt");
    path_std_fs::write(
        &editor,
        "#!/bin/sh\ncount=0\n[ ! -f \"$EDIT_CAPTURE.count\" ] || read -r count < \"$EDIT_CAPTURE.count\"\n\
         count=$((count + 1))\nprintf '%s\\n' \"$count\" > \"$EDIT_CAPTURE.count\"\n\
         while IFS= read -r line; do printf '%s\\n' \"$line\"; done < \"$1\" > \"$EDIT_CAPTURE\"\n\
         printf 'editor returned %s\\n' \"$count\" > \"$1\"\n",
    )?;
    path_std_fs::set_permissions(&editor, path_std_fs::Permissions::from_mode(0o700))?;
    let mut command = fixture.command(None);
    command
        .env("EDITOR", &editor)
        .env("EDIT_CAPTURE", &captured);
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

    term.send_clear_prompt_key()?;
    term.send_line(":prompt respond")?;
    term.wait_for("editor returned 2", deadline)?;
    assert_quoted_response(&captured, concurrent)?;

    term.send_clear_prompt_key()?;
    term.send_line(":prompt respond-history")?;
    term.wait_for("editor returned 3", deadline)?;
    let history = path_std_fs::read_to_string(&captured)?;
    for text in ["first preview prompt", &older, newer, concurrent] {
        assert!(history.contains(text), "{history}");
    }

    term.send_clear_prompt_key()?;
    term.send_line(":blob export clipboard abcdef0123456789abcdef01 --unknown")?;
    term.wait_for("usage: :blob export clipboard KEY", deadline)?;
    term.send_line(":blob edit")?;
    term.wait_for("usage: :blob edit KEY", deadline)?;

    drop(observer);
    term.finish()?;
    fixture.require_boot_gone(session_id.as_str())?;
    fixture.complete();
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
