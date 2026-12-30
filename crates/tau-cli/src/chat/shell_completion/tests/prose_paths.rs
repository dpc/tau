use super::*;

/// Requests carry only the decoded cursor token; replies preserve surrounding
/// prose and place the cursor on a UTF-8 boundary.
#[test]
fn prose_paths_preserve_draft_and_cursor_on_reply() {
    let literal = "./README.md looks like shit. It supposed to be a human-facing informative, high level intro to\nproject, and instead it's full of commits and super low level dev details. You can look how ";
    for (before, word, prefix, after) in [
        (literal, "./", "./", ""),
        ("check users' ", "./src", "./src", ""),
        ("open ", "./users'", "./users'", " secret prose"),
        ("open ", "'./hé", "'./hé", " existing tail"),
        ("open ", "'./hé", "'./hé", " then it's done"),
        ("doesn't trigger ", "./", "./", ""),
        ("l'été\nopen ", "'./hé llo'", "'./hé", " résumé"),
        ("open ", "'./it's here'", "'./it's", " résumé"),
        ("it's ", "./héllo", "./hé", " 世界"),
        ("!remote ", "'./hé'next", "'./hé", " tail"),
    ] {
        let buffer = format!("{before}{word}{after}");
        let cursor = before.len() + prefix.len();
        let parsed = token(&buffer, cursor).expect("cursor token");
        assert_eq!(parsed.before, before);
        assert_eq!(parsed.after, after);
        let (cache, _receiver) = cache();
        let client = Client::new("session".parse().expect("session"));
        let target = Target {
            instance: "remote".parse().expect("instance"),
            nonce: "process".to_owned(),
        };
        let draft = Draft {
            generation: 0,
            buffer,
            cursor,
            agent: None,
            targets: vec![target.clone()],
            fuzzy: false,
        };
        let [request]: [Request; 1] = completion_requests(&client, &draft)
            .expect("completion requests")
            .try_into()
            .expect("one completion request");
        let Operation::Complete { token, .. } = request.operation else {
            panic!("expected path completion request");
        };
        assert_eq!(token, prefix.trim_start_matches('\''));
        let context = request.context;
        {
            let mut state = cache.state.lock().expect(MUTEX_POISONED);
            state.draft = Some(draft);
            state.pending.insert(
                context.request_id.clone(),
                Pending {
                    context: context.clone(),
                    target: target.clone(),
                    deadline: Instant::now() + Duration::from_secs(1),
                },
            );
        }
        assert!(cache.accept(
            context,
            target,
            vec![PathCandidate {
                value: "./hé llo".to_owned(),
                directory: false,
            }],
        ));
        let state = cache.state.lock().expect(MUTEX_POISONED);
        let result = &state.results[0];
        let insertion = "./hé\\ llo";
        assert_eq!(result.replacement, format!("{before}{insertion}{after}"));
        assert_eq!(result.cursor, before.len() + insertion.len());
        assert!(result.replacement.is_char_boundary(result.cursor));
    }
}
