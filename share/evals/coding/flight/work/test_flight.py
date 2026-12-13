import asyncio
import unittest

from flight import Flights


class FlightTest(unittest.IsolatedAsyncioTestCase):
    async def test_share_pending_result(self):
        flights = Flights()
        started = asyncio.Event()
        joined = asyncio.Event()
        release = asyncio.Event()
        calls = []

        async def load():
            calls.append("load")
            started.set()
            await release.wait()
            return "value"

        async def join():
            joined.set()
            return await flights.get("key", load)

        first = asyncio.create_task(flights.get("key", load))
        await started.wait()
        second = asyncio.create_task(join())
        await joined.wait()
        release.set()
        self.assertEqual(await asyncio.gather(first, second), ["value", "value"])
        self.assertEqual(calls, ["load"])

    async def test_reload_after_success(self):
        flights = Flights()

        async def load():
            return object()

        self.assertIsNot(await flights.get("key", load), await flights.get("key", load))
