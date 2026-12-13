import asyncio


class Flights:
    def __init__(self):
        self._active = {}

    async def get(self, key, factory):
        task = self._active.get(key)
        if task is None:
            task = asyncio.create_task(self._load(key, factory))
            self._active[key] = task
        return await task

    async def _load(self, key, factory):
        try:
            return await factory()
        finally:
            self._active.pop(key, None)
