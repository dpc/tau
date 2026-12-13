import asyncio


class _Flight:
    def __init__(self, task):
        self.task = task
        self.callers = 0


def _retrieve_error(task):
    if not task.cancelled():
        task.exception()


class Flights:
    def __init__(self):
        self._active = {}

    async def get(self, key, factory):
        flight = self._active.get(key)
        if flight is None or flight.task.done():
            # Invoke the factory inside the shared task.
            async def load():
                return await factory()

            task = asyncio.create_task(load())
            task.add_done_callback(_retrieve_error)
            flight = self._active[key] = _Flight(task)
        flight.callers += 1
        try:
            return await asyncio.shield(flight.task)
        finally:
            flight.callers -= 1
            if flight.callers == 0 and self._active.get(key) is flight:
                del self._active[key]
                if not flight.task.done():
                    flight.task.cancel()
