#!/bin/sh
# Deploy the hosted store and give the daily clean-up the same image. `fly deploy` doesn't know about that
# machine, because Fly has schedules only on machines made by `fly machine run`.
#
#   deploy/ship.sh [arguments for `fly deploy`]
#
# The new clean-up machine starts once right away, which shows whether it works: `fly logs`.
set -eu
cd "$(dirname "$0")/.."
app=$(sed -n 's/^app = "\(.*\)"/\1/p' fly.toml)
region=$(sed -n 's/^primary_region = "\(.*\)"/\1/p' fly.toml)
label="$app-$(git rev-parse --short HEAD)-$(date +%s)"
fly deploy --image-label "$label" "$@"
old=$(fly machine list -a "$app" --json | python3 -c 'import json, sys; print(*[m["id"] for m in json.load(sys.stdin) if m.get("name") == "cleanup"])')
for id in $old; do fly machine destroy --force -a "$app" "$id"; done
# The models and the daily limit are fly.toml's; its secrets, the database's address among them, come with the app.
set -- $(sed -n -e 's/^  \([A-Z]*_MODEL\) = "\(.*\)"/-e \1=\2/p' -e 's/^  \(MEM_CLEANUP_PAIRS\) = "\(.*\)"/-e \1=\2/p' fly.toml)
fly machine run "registry.fly.io/$app:$label" sh /usr/local/bin/start cleanup \
  -a "$app" --name cleanup --region "$region" --schedule daily --restart no --vm-size shared-cpu-2x --vm-memory 1024 "$@"
