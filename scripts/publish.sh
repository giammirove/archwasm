#!/bin/bash
# Publish dist/ on GitHub Pages: attaches it to a new release, which starts the deployment.
# Usage: publish.sh [TAG]    Needs `gh`, a pushed repository, and Pages set to "GitHub Actions".
set -euo pipefail
cd "$(dirname "$0")/.."
tag=${1:-site-$(date -u +%Y%m%d-%H%M%S)}
[ -f dist/disk.json ] || { echo "run scripts/build-site.mjs first" >&2; exit 1; }
trap 'rm -f build/site.tar' EXIT
tar -cf build/site.tar --owner=0 --group=0 --numeric-owner --sort=name -C dist .
ls -lh build/site.tar
[ -z "${DRY_RUN:-}" ] || { tar -tf build/site.tar | wc -l; exit 0; }
gh release create "$tag" build/site.tar --title "$tag" --notes "Built site; deployed by the Pages workflow."
