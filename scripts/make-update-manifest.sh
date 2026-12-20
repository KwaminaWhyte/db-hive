#!/usr/bin/env bash
# Write latest.json, the manifest the app's update check reads from
# https://github.com/KwaminaWhyte/db-hive/releases/latest/download/latest.json
#
#   scripts/make-update-manifest.sh <version> [out-file]
#
# The version is checked against crates/dbhive-slint/Cargo.toml, and the notes
# are that version's section of CHANGELOG.md. A release without this file
# makes every installed app's update check fail with a 404.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION="${1:?usage: make-update-manifest.sh <version> [out-file]}"
VERSION="${VERSION#v}"
OUT="${2:-latest.json}"

CARGO_VERSION="$(grep -m1 '^version' "$ROOT/crates/dbhive-slint/Cargo.toml" | cut -d'"' -f2)"
if [[ "$VERSION" != "$CARGO_VERSION" ]]; then
  echo "version $VERSION does not match Cargo.toml ($CARGO_VERSION)" >&2
  exit 1
fi

python3 - "$VERSION" "$ROOT/CHANGELOG.md" "$OUT" <<'PY'
import datetime, json, re, sys

version, changelog, out = sys.argv[1:4]
text = open(changelog, encoding="utf-8").read()
match = re.search(
    r"^## " + re.escape(version) + r"[^\n]*\n(.*?)(?=^## |\Z)", text, re.S | re.M
)
if not match or not match.group(1).strip():
    sys.exit(f"CHANGELOG.md has no section for {version}")
manifest = {
    "version": version,
    "notes": match.group(1).strip(),
    "pub_date": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
}
with open(out, "w", encoding="utf-8") as f:
    json.dump(manifest, f, indent=2, ensure_ascii=False)
    f.write("\n")
print(f"wrote {out} for {version}")
PY
