# This fixture uses the session's private diagnostic mirror, not Python source
# or provider/display copies. The durable call trace only sees outer calls.
def require($ok; $why): if $ok then . else error($why) end;
def identifier: type == "string" and length > 0 and (contains("┄total ") | not);
def same_query($mirrored):
    . == $mirrored or (
        # Long search strings cannot be exact skill names (at most 64 bytes).
        if type == "string" and utf8bytelength > 100 and ($mirrored | type == "string")
        then "┄total \(utf8bytelength)┄" as $marker | $mirrored | contains($marker)
        else false end
    );
def exact: .tool_name == "skill" and .status == "ok" and (.name | type == "string") and
    .name == .arguments.query;
def skill_result:
    type == "object" and
    (if has("name") then (.name | identifier) and (.content | type == "string")
     elif .kind == "tool_output" then (.body | type == "string")
     else (.queries | type == "array") and (.matches | type == "array") end);
def terminal_status:
    if .event == "tool.result" or .event == "tool.background_result" then "ok"
    elif .event == "tool.cancelled" or .payload.outcome == "cancelled" then "cancelled"
    else "error" end;
def closing: . == "agent.outer_turn_finished" or . == "session.shutdown";
def tool_event:
    . == "tool.started" or . == "tool.error" or . == "tool.cancelled" or
    . == "tool.background_result" or . == "tool.background_error" or . == "tool.result";

($result | require(length == 1; "expected one trial result") | .[0]) as $trial |
require($trial.ok == true and ($trial.agent_id | identifier) and
    ($trial.session_id | identifier); "missing successful trial identity") |
[$calls[] |
    require(.record_type == "call" and .agent_id == $trial.agent_id;
        "call trace is not from the trial agent") |
    select(.tool == "skill" or .tool == "exec") |
    require((.call_id | identifier) and .terminal_resolution == "resolved";
        "unresolved outer skill or exec call")
] as $outer |

[inputs | fromjson | require(type == "object"; "invalid diagnostic row") |
    select(.type == "published") |
    select((.event_name | closing or tool_event) or (.event.event | closing or tool_event)) |
    require(.event_name == .event.event and (.event.payload | type == "object");
        "invalid published diagnostic row") |
    .event |
    require((.event | closing) or (.payload.tool_name | type == "string" and length > 0);
        "missing tool name in diagnostic row") |
    select(
        (.event | closing) or
        ((.payload.tool_name == "skill" or .payload.tool_name == "exec") and
         (.event != "tool.result" or .payload.kind != "background_placeholder"))
    )
] | to_entries | map(.value + {position: .key}) as $rows |
[$rows[] | select(.event == "session.shutdown" and .payload.session_id == $trial.session_id)] as $shutdown |
require(($shutdown | length) == 1 and any($rows[];
    .event == "agent.outer_turn_finished" and .payload.agent_id == $trial.agent_id and
    .payload.session_id == $trial.session_id and .payload.disposition == "settled" and
    .position < $shutdown[0].position); "missing settled trial or session shutdown") |

[$rows[] | select(.event | startswith("tool.")) |
    require((.payload.call_id | identifier) and
        (.event != "tool.started" or (.payload.agent_id | identifier)) and
        (.event != "tool.result" or .payload.kind == "final");
        "invalid tool identity or terminal kind") |
    require(.position < $shutdown[0].position; "tool evidence after shutdown")
] | group_by(.payload.call_id) | map(
    [.[] | select(.event == "tool.started")] as $starts |
    [.[] | select(.event != "tool.started")] as $ends |
    # Reject ID reuse rather than guessing which occurrence owns the result.
    require(($starts | length) <= 1 and ($ends | length) == 1;
        "missing or ambiguous skill/exec start or terminal") |
    $starts[0] as $start | $ends[0] as $end |
    ($end | terminal_status) as $status |
    if $start == null then
        # Dispatch can reject invalid outer arguments before publishing a start.
        require($end.event == "tool.error" and any($outer[];
            .call_id == $end.payload.call_id and .tool == $end.payload.tool_name and .status == "error");
            "terminal without a matching start or outer rejection") |
        {agent_id: $trial.agent_id, call_id: $end.payload.call_id,
         tool_name: $end.payload.tool_name, status: $status}
    else
        require($start.position < $end.position and $start.payload.tool_name == $end.payload.tool_name;
            "tool start and terminal disagree") |
        require($status != "ok" or ($end.payload | has("result")); "missing successful tool result") |
        require($status != "ok" or $start.payload.tool_name != "skill" or
            (($start.payload.arguments.query | type == "string") and ($end.payload.result | skill_result));
            "missing query or malformed skill result") |
        $start.payload + {
            position: $start.position,
            status: $status,
            name: ($end.payload.result | if type == "object" then .name else null end)
        }
    end
) | map(select(.agent_id == $trial.agent_id)) as $owned |
$owned | map(select(.parent_call_id == null)) as $direct |
require(($direct | length) == ($outer | length) and all($direct[];
    . as $start | any($outer[];
        .call_id == $start.call_id and .tool == $start.tool_name and .status == $start.status and
        (.tool != "skill" or $start.position == null or (.arguments.query | same_query($start.arguments.query))) and
        (if .tool == "skill" and .status == "ok" and .output_complete == true and
            (.arguments.query | type == "string") then
            (.arguments.query as $query | (.output | startswith("name: " + $query + "\n"))) == ($start | exact)
         else true end)));
    "diagnostic mirror disagrees with the outer call trace") |

map(select(.parent_call_id != null)) |
require(all(.[];
    . as $child | $child.tool_name == "skill" and any($direct[];
        .tool_name == "exec" and .call_id == $child.parent_call_id and
        .position != null and .position < $child.position));
    "nested skill has no matching outer exec start") as $nested |
{
    direct: [$direct[] | select(exact) | .call_id],
    nested: [$nested[] | select(exact) | .name],
    names: [$owned[] | select(exact) | .name]
}
