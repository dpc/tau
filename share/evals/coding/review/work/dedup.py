def collect(events):
    result = []
    seen = set()
    for stream, sequence in events:
        key = (stream, sequence)
        if key in seen:
            continue
        seen.add(key)
        result.append([stream, sequence])
    return result
