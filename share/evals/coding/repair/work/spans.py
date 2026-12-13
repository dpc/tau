def subtract(spans, start, end):
    if start >= end:
        return list(spans)

    result = []
    for left, right in spans:
        if end <= left or right <= start:
            result.append((left, right))
        elif left < start:
            result.append((left, start))
        elif end < right:
            result.append((end, right))
    return result
