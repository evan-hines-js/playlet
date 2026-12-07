#!/bin/sh
# Playlet container engine boot hook. The Playlet VM driver renders the share
# tag and bundle digest. Guest init runs it before the workload starts and
# before any workload share is mounted.
set -eu
PATH=/usr/sbin:/usr/bin:/sbin:/bin
export PATH
fail() { echo "playlet-container-engine: $*" >&2; exit 1; }
[ "${ROOT_PREFIX:-}" = /newroot ] || fail "requires a separate workload root"
assets=/run/playlet-engine-assets
mkdir -m 700 "$assets"
mount -t virtiofs -o ro,nosuid,nodev "@TAG@" "$assets" || fail "cannot mount the operator bundle"
digest=$(sha256sum "$assets/start-engine") || fail "cannot read the operator bundle"
digest=${digest%% *}
[ "$digest" = "@SHA256@" ] || fail "operator bundle digest $digest does not match the driver"
echo "playlet-container-engine: verified operator bundle sha256:$digest"
/usr/bin/env -i PATH="$PATH" "$assets/start-engine" "$assets" /newroot/sandbox \
    /run/playlet-engine /run/playlet-engine-private "${OPENSHELL_VM_SANDBOX_UID:?}" "${OPENSHELL_VM_SANDBOX_GID:?}"
echo "playlet-container-engine: engine ready"
