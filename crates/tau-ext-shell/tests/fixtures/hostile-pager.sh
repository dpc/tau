#!/bin/sh
# Consume closed input like a pager, then model a pager that still waits for a
# terminal acknowledgement after EOF.
cat >/dev/null
if [ -n "${TAU_TEST_PAGER_READY:-}" ]; then
  printf R >"$TAU_TEST_PAGER_READY"
fi
sleep 10
