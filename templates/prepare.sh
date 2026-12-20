#!/bin/bash
# Called once per boot in the private /run/canister directory.
set -euo pipefail
export LC_ALL=C

status=$(curl -fsS --noproxy '*' --connect-timeout 3 --max-time 15 \
    --max-filesize 4096 -H 'Metadata-Flavor: Google' -D headers -o reference \
    -w '%{http_code}' http://169.254.169.254/computeMetadata/v1/instance/attributes/canister-image)
test "$status" = 200 && grep -Eiq '^metadata-flavor:[[:space:]]*Google[[:space:]]*$' headers || {
    echo 'canister: invalid metadata response' >&2
    exit 1
}

# One reference, optionally terminated by a newline. Never source metadata.
# read -d '' succeeds on a NUL. Only EOF is a valid terminator here.
if IFS= read -r -d '' image <reference; then
    echo 'canister: unexpected NUL in image reference' >&2
    exit 1
fi
image=${image%$'\n'}
if ! [[ "$image" =~ ^[a-zA-Z0-9[]([][a-zA-Z0-9._:/-]*)(@sha256:[a-f0-9]{64})?$ ]]; then
    echo 'canister: canister-image must contain one Docker image reference' >&2
    exit 1
fi

# Only select the COS service-account helper for Google registry hosts.
registry=${image%%/*}
if [[ "$image" == */* && "$registry" =~ ^(gcr\.io|[a-z0-9-]+\.gcr\.io|[a-z0-9-]+-docker\.pkg\.dev)$ ]]; then
    docker-credential-gcr configure-docker --registries "$registry"
fi
docker pull "$image"

# A failed pull leaves the previous container intact. Only remove our own
# stopped container, without force. Docker rejects any other name collision.
previous=$(docker container ls --all --quiet --no-trunc --filter 'name=^/canister$' \
    --filter 'label=io.iqlusion.canister=1')
if [[ -n "$previous" ]]; then
    docker container rm "$previous"
fi
