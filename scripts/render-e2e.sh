#!/usr/bin/env bash
# Runs one ignored browser rendering test (its server is a Rust test in src/) with its
# Playwright driver, and fails when either side fails:
#   scripts/render-e2e.sh <module::test> <port> <driver.mjs>
#   e.g. ENGINE=webkit scripts/render-e2e.sh cu_e2e::cu_e2e 18790 scripts/cu-e2e.mjs
# The server asserts on what the browser drew and exits after its last session. It is
# stopped if it does not come up, if the driver fails, or after RENDER_E2E_TIMEOUT seconds.
set -u
test=$1 port=$2 driver=$3
limit=${RENDER_E2E_TIMEOUT:-300}

set -m # the server gets its own process group: cargo and the test binary stop together
cargo test --locked --release "$test" -- --ignored --exact --nocapture &
server=$!
set +m
driver_pid=
stop() {
  [[ -n $driver_pid ]] && kill "$driver_pid" 2>/dev/null
  kill -- -"$server" 2>/dev/null
  wait "$server" 2>/dev/null
}
# Cancelled (Ctrl-C, a stopped CI step): take the driver and the server's process group too.
trap 'stop; exit 130' INT TERM

# Wait for the server (cargo may still be compiling); give up if it exits first.
start=$SECONDS
until curl -fs -o /dev/null "http://127.0.0.1:$port/ping"; do
  if ! kill -0 "$server" 2>/dev/null; then
    wait "$server"
    echo "render-e2e: $test exited before serving (status $?)" >&2
    exit 1
  fi
  if (( SECONDS - start > limit )); then
    echo "render-e2e: $test did not serve on port $port within ${limit}s" >&2
    stop
    exit 1
  fi
  sleep 1
done

# In the background, so a cancel's trap runs at once rather than after the driver.
node "$driver" &
driver_pid=$!
if ! wait "$driver_pid"; then
  echo "render-e2e: $driver failed" >&2
  stop
  exit 1
fi
driver_pid=

# The driver is done: the server should finish its checks and exit on its own.
start=$SECONDS
while kill -0 "$server" 2>/dev/null; do
  if (( SECONDS - start > 60 )); then
    echo "render-e2e: $test still running 60s after $driver finished" >&2
    stop
    exit 1
  fi
  sleep 1
done
wait "$server"
status=$?
if (( status != 0 )); then
  echo "render-e2e: $test failed (status $status)" >&2
  exit 1
fi
