import asyncio
import json
import re


class updates:
    def __init__(self, f):
        self._handle = f.handle
        self._exhausted = False

    def __aiter__(self):
        return self

    async def __anext__(self):
        if self._exhausted:
            raise StopAsyncIteration
        event = await next_update(self._handle)
        if event is None:
            self._exhausted = True
            raise StopAsyncIteration
        return event
