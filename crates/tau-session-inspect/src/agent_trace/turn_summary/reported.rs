//! Only harness-accepted omitted trailer bytes are report evidence. Do not
//! scrape assistant prose, restore provider history, or use another agent's
//! watch.
use tau_proto::response_trailer::{OmittedText, STATUS_PREFIX, normalize_status_title};
use tau_proto::{ContentPart, ContextItem};

pub(super) fn last_report(
    output: &[ContextItem],
    accepted_omissions: &[OmittedText],
) -> Option<String> {
    let mut last = None;
    for cuts in accepted_omissions.chunk_by(|a, b| a.item == b.item) {
        let ContextItem::Message(msg) = output.get(cuts[0].item)? else {
            continue;
        };
        let mut iter = cuts.iter().peekable();
        let mut base = 0;
        let mut end = 0;
        let mut run = String::new();
        for (n, part) in msg.content.iter().enumerate() {
            // Citations occupy no bytes in the harness's directive parser.
            if matches!(
                part,
                ContentPart::UrlCitation { .. } | ContentPart::CitationMetadataInvalid
            ) {
                continue;
            }
            let ContentPart::Text { text } = part else {
                inspect(&run, &mut last);
                run.clear();
                continue;
            };
            let mut removed = 0;
            while let Some(cut) = iter.next_if(|c| c.part == n) {
                let pos = base + cut.offset;
                if pos != end {
                    inspect(&run, &mut last);
                    run.clear();
                }
                run.push_str(&cut.text);
                end = pos + cut.text.len();
                removed += cut.text.len();
            }
            base += text.len() + removed;
        }
        inspect(&run, &mut last);
    }
    last
}

fn inspect(run: &str, last: &mut Option<String>) {
    for line in run.lines() {
        if let Some(value) = line.strip_prefix(STATUS_PREFIX)
            && let Some((phase, title)) = value.split_once(" - ")
            && matches!(phase, "working" | "waiting" | "blocked" | "done")
            && let Ok(title) = normalize_status_title(title)
        {
            *last = Some(format!(
                "{phase} - {}",
                tau_proto::visible_escape_metadata(title)
            ));
        }
    }
}
