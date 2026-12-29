#!/bin/sh
# "silent 60 s during a 55 GiB model load" (§6 gap marker), time-scaled for CI:
# the mechanism is heartbeat_s vs idle wall time, not the 60.
echo "strata generate: dense weights loading"
sleep "${SILENCE_SECS:-1.5}"
echo "strata-vision: model files loaded in 1.7 s"
