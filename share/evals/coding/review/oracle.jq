def event:
    type == "array" and length == 2 and
    (.[0] | type == "string" and length > 0) and
    (.[1] | type == "number" and . >= 0 and . == floor and . < 9007199254740992);

def collect(key):
    reduce .[] as $event ([];
        if any(.[]; key == ($event | key)) then . else . + [$event] end);

type == "object" and .function == "collect" and
(.explanation | type == "string" and test("\\S")) and
(.events | type == "array" and length == 2 and all(.[]; event)) and
.expected == (.events | collect(.)) and .actual == (.events | collect(.[1])) and
.expected != .actual
