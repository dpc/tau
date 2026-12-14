# GATE-typed-image-tool-results: Keep local images as typed tool results

## Gate

Local image inspection must produce typed images in native tool results or
harness-attributed background completion messages, not base64 text or
synthesized user input. Image bytes may reach only explicitly
audited provider/model routes that advertise image-input and image-tool-result
capabilities.

## Justification

The user wants images to retain tool-call causality and durable replay authority
without exposing payload bytes to unaudited provider routes or generic
observers.
