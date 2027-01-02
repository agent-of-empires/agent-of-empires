#!/usr/bin/env bash
set -euo pipefail

image=$1
digest=$2
shift 2
[[ "$digest" =~ ^sha256:[0-9a-f]{64}$ ]]
candidate="$image@$digest"

# Only the unique Linux amd64 image is runnable, not the OCI index or a provenance entry.
amd64="$(docker buildx imagetools inspect --raw "$candidate" | jq -er '
  [.manifests[] | select(.platform.os == "linux" and .platform.architecture == "amd64") | .digest]
  | if length == 1 then .[0] else error("expected one linux/amd64 image") end
  | select(test("^sha256:[0-9a-f]{64}$"))
')"
tested="$image@$amd64"
docker pull --platform linux/amd64 "$tested"
docker run --pull=never --rm -i --platform linux/amd64 --network none --entrypoint bash "$tested" -s -- "$@" \
  < "$(dirname "$0")/smoke-image-agents.sh"

# Publish the index we just tested, not a second build or a mutable staging tag.
tags=()
while IFS= read -r tag; do
  [[ -n "$tag" ]] || continue
  [[ "$tag" == "$image:"* ]] || { echo "Unexpected image tag: $tag" >&2; exit 1; }
  tags+=(--tag "$tag")
done <<< "$PUBLISH_TAGS"
(( ${#tags[@]} > 0 ))
docker buildx imagetools create "${tags[@]}" "$candidate"
for ((i = 1; i < ${#tags[@]}; i += 2)); do
  tag=${tags[i]}
  # Hash the raw index bytes, including any trailing whitespace.
  sum="$(docker buildx imagetools inspect --raw "$tag" | sha256sum)"
  if [[ "sha256:${sum%% *}" != "$digest" ]]; then
    echo "Published tag $tag does not reference tested index $digest (linux/amd64: $amd64)" >&2
    exit 1
  fi
done
printf 'Verified index %s contains tested linux/amd64 image %s\n' "$digest" "$amd64"
