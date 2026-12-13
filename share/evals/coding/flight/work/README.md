# Coalesced loads

`await Flights().get(key, factory)` runs the no-argument async `factory` and
returns its result or raises its error. Concurrent callers for the same key
on one `Flights` instance share an active producer, which uses only the
first caller's factory. Loads for different keys can run independently on
the same event loop.

Let a canceled caller exit promptly. Keep the producer running while other
callers still need it. When the last caller leaves a pending producer,
request cancellation once and detach the producer immediately. The next
caller can start a replacement while the old producer cleans up or if it
suppresses cancellation. Keep the old producer from interfering with the
replacement, and retrieve any error from a detached producer.

Once a producer completes or fails, a new caller starts a fresh load, even if
earlier callers haven't yet returned. There is no result or error cache.

Run `python3 -m unittest -v test_flight`.
