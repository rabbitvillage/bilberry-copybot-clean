#!/bin/sh
set -eu
# This runs only in the new project's source directory under a bounded build unit.
# Tests use synthetic data and never authenticate or submit real orders.
export CARGO_PROFILE_DEV_DEBUG=0
export CARGO_PROFILE_TEST_DEBUG=0
export CARGO_INCREMENTAL=0
cargo test --locked --all-targets --jobs 1
cargo build --locked --bin bilberry-copybot --jobs 1
