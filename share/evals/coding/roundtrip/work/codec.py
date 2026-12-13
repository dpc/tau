import json
from dataclasses import dataclass


@dataclass
class Diagnostic:
    message: str
    cause: "Cause | None" = None


@dataclass
class Cause:
    kind: str
    diagnostic: Diagnostic


def _encode(diagnostic):
    record = {"message": diagnostic.message}
    if diagnostic.cause is not None:
        record["cause"] = {
            "kind": diagnostic.cause.kind,
            "diagnostic": _encode(diagnostic.cause.diagnostic),
        }
    return record


def _decode(record):
    cause = record.get("cause")
    return Diagnostic(
        record["message"],
        None if cause is None else Cause(cause["kind"], _decode(cause["diagnostic"])),
    )


def dumps(diagnostic):
    return json.dumps(_encode(diagnostic))


def loads(payload):
    return _decode(json.loads(payload))
