_page_missing = object()
_page_cursor = ["", 0]


def page(text=_page_missing):
    if text is _page_missing:
        text, start = _page_cursor
        if not text:
            print("[no more pages]")
            return
    else:
        if not isinstance(text, str):
            raise TypeError("page expects a text string")
        start = 0

    # Retain the original string and encode only a bounded window. Every
    # code point takes at least one byte, so a single extra code point is
    # enough to tell whether more text remains beyond the byte limit.
    limit = 4096
    data = text[start : start + limit + 1].encode("utf-8")
    end = min(limit, len(data))
    if end < len(data):
        # Prefer a newline near the end, but advance even on unbroken text.
        newline = data.rfind(b"\n", limit // 2, end)
        if newline != -1:
            end = newline + 1
        else:
            while data[end] & 0xc0 == 0x80:
                end -= 1

    chunk = data[:end].decode("utf-8")
    if chunk:
        print(chunk, end="" if chunk.endswith("\n") else "\n")
    if end < len(data):
        _page_cursor[:] = [text, start + len(chunk)]
        print("[more text; call page()]")
    else:
        _page_cursor[:] = ["", 0]
