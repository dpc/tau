use serde_json::json;
use tau_proto::{OpaqueProviderItem, ReasoningTextItem, ReasoningTextKind};

use super::*;

#[test]
fn conservation_detects_missing_or_replaced_silent_final_between_neighbors() {
    let reasoning = json!({"type":"reasoning","encrypted_content":"fixture"});
    let message = json!({"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":""}]});
    let hosted = json!({"type":"web_search_call","status":"completed"});
    let output = [reasoning.clone(), message, hosted.clone()];
    let opaque =
        |item: &Value| OpaqueProviderItem::from_raw_json(item.to_string()).expect("opaque fixture");
    let mut report = vec![
        ContextItem::ReasoningText(ReasoningTextItem {
            kind: ReasoningTextKind::Summary,
            text: "summary".into(),
        }),
        ContextItem::Reasoning(opaque(&reasoning)),
        crate::common::assistant_text_item_with_phase_and_raw(
            "",
            Some(MessagePhase::FinalAnswer),
            None,
            vec![],
        ),
        ContextItem::UnknownProviderItem(opaque(&hosted)),
    ];
    assert_eq!(first_mismatch(&output, &report), None);
    assert_eq!(first_mismatch(&[], &report), None);
    // The terminal may list only the final, omitting preceding reasoning.
    assert_eq!(first_mismatch(&output[1..2], &report[..3]), None);
    assert_eq!(
        first_mismatch(
            &[json!({"type":"message","role":"assistant","content":[]})],
            &report
        ),
        None
    );
    report.remove(2);
    let missing = Some(Mismatch {
        index: 1,
        expected: Shape::Assistant {
            phase: Some(MessagePhase::FinalAnswer),
            empty: true,
        },
        actual: Some(Shape::Opaque),
    });
    assert_eq!(first_mismatch(&output, &report), missing);
    report.push(report[2].clone());
    assert_eq!(first_mismatch(&output, &report), missing);
}
