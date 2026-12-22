#!/bin/bash
# Check that the built RustStream.app stays open and loads the libmpv inside it.
set -euo pipefail
cd "$(dirname "$0")/../.."

log=target/macos/start.log
DYLD_PRINT_LIBRARIES=1 target/macos/RustStream.app/Contents/MacOS/RustStream > "$log" 2>&1 &
pid=$!
sleep 15
kill -0 $pid || { cat "$log"; exit 1; }
kill $pid
grep 'RustStream.app/Contents/Frameworks/libmpv.2.dylib' "$log" || { cat "$log"; exit 1; }
