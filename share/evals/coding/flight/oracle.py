import asyncio
import gc
import unittest

from flight import Flights


async def turns():
    """Cross a scheduling boundary without waiting for wall-clock time."""
    loop = asyncio.get_running_loop()
    barrier = loop.create_future()
    loop.call_soon(barrier.set_result, None)
    await barrier


class Load:
    def __init__(self, value, *, clean_up=False, error=False):
        self.value = value
        self.clean_up = clean_up
        self.error = error
        self.starts = 0
        self.cancels = 0
        self.cancel_requests = 0
        self.release = asyncio.Event()
        self.finished = asyncio.Event()

    async def __call__(self):
        self.starts += 1
        try:
            try:
                await self.release.wait()
            except asyncio.CancelledError:
                self.cancels += 1
                # Requests made in the same turn can deliver just one exception.
                task = asyncio.current_task()
                if hasattr(task, "cancelling"):
                    self.cancel_requests = task.cancelling()
                if not self.clean_up:
                    raise
                await self.release.wait()
            if self.error:
                raise ValueError(self.value)
            return self.value
        finally:
            self.finished.set()


class FlightOracle(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.flights = Flights()
        self.loads = []
        self.callers = []
        self.addAsyncCleanup(self.finish)

    def load(self, value, **kwargs):
        load = Load(value, **kwargs)
        self.loads.append(load)
        return load

    def get(self, load, key="key"):
        entering = asyncio.Event()

        async def call():
            entering.set()
            return await self.flights.get(key, load)

        task = asyncio.create_task(call())
        self.callers.append(task)
        return task, entering

    async def until(self, condition, message):
        for _ in range(24):
            if condition():
                return
            await turns()
        self.assertTrue(condition(), message)

    async def outcome(self, task):
        await self.until(task.done, "caller did not finish")
        return (await asyncio.gather(task, return_exceptions=True))[0]

    async def finish(self):
        for load in self.loads:
            load.release.set()
        for task in self.callers:
            if not task.done():
                task.cancel()
        await asyncio.gather(*self.callers, return_exceptions=True)


class Peers(FlightOracle):
    async def test_canceling_one_caller_keeps_the_joined_peer(self):
        load = self.load("shared")
        unused = self.load("should not start")
        first, _ = self.get(load)
        await self.until(lambda: load.starts, "producer did not start")
        second, entering = self.get(unused)
        await self.until(entering.is_set, "peer did not enter get")

        first.cancel()
        self.assertIsInstance(await self.outcome(first), asyncio.CancelledError)
        load.release.set()
        self.assertEqual(await self.outcome(second), "shared")
        self.assertEqual((load.starts, load.cancels, unused.starts), (1, 0, 0))


class Departure(FlightOracle):
    async def test_last_departure_detaches_during_old_cleanup(self):
        old = self.load("old", clean_up=True, error=True)
        new = self.load("replacement")
        unused = self.load("should not start")
        errors = []
        loop = asyncio.get_running_loop()
        handler = loop.get_exception_handler()
        loop.set_exception_handler(lambda _, context: errors.append(context["message"]))
        self.addCleanup(loop.set_exception_handler, handler)

        first, _ = self.get(old)
        await self.until(lambda: old.starts, "old producer did not start")
        first.cancel()
        self.assertIsInstance(await self.outcome(first), asyncio.CancelledError)
        await self.until(lambda: old.cancels, "last departure did not cancel producer")
        # A canceled caller may retain its get() frame, and hence the old load.
        self.callers.remove(first)
        del first

        replacement, _ = self.get(new)
        await self.until(lambda: new.starts, "old cleanup blocked replacement")
        old.release.set()
        await self.until(old.finished.is_set, "old producer did not finish cleanup")
        await turns()
        joined, entering = self.get(unused)
        await self.until(entering.is_set, "another caller did not enter get")
        new.release.set()
        self.assertEqual(await self.outcome(replacement), "replacement")
        self.assertEqual(await self.outcome(joined), "replacement")
        self.assertEqual((old.cancels, new.starts, unused.starts), (1, 1, 0))
        self.assertLessEqual(old.cancel_requests, 1)
        self.flights = None
        gc.collect()
        await turns()
        self.assertEqual(errors, [])


class Retry(FlightOracle):
    async def test_failure_fans_out_and_other_keys_can_finish(self):
        failing = self.load("bad", error=True)
        unused = self.load("should not start")
        other = self.load("independent")
        first, _ = self.get(failing)
        await self.until(lambda: failing.starts, "producer did not start")
        second, entering = self.get(unused)
        await self.until(entering.is_set, "peer did not enter get")
        other.release.set()
        independent, _ = self.get(other, key="other")
        self.assertEqual(await self.outcome(independent), "independent")
        failing.release.set()
        for caller in (first, second):
            error = await self.outcome(caller)
            self.assertIsInstance(error, ValueError)
            self.assertEqual(str(error), "bad")
        self.assertEqual((failing.starts, unused.starts), (1, 0))
        retry, _ = self.get(other)
        self.assertEqual(await self.outcome(retry), "independent")
        self.assertEqual(other.starts, 2)

    async def test_retry_queued_before_existing_callers_resume(self):
        new = self.load("next")
        new.release.set()
        for error in (False, True):
            with self.subTest(error=error):
                retry = []

                async def load():
                    retry.append(self.get(new)[0])
                    if error:
                        raise ValueError("failed")
                    return "first"

                first, _ = self.get(load)
                result = await self.outcome(first)
                if error:
                    self.assertIsInstance(result, ValueError)
                else:
                    self.assertEqual(result, "first")
                self.assertEqual(await self.outcome(retry[0]), "next")
